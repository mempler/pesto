use std::fs;
use std::mem;
use std::panic;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use log::debug;
use log::error;
use log::info;
use lsp_server::Connection;
use lsp_server::ReqQueue;
use parking_lot::RwLock;
use rustc_hash::FxHashSet;
use starpls_bazel::build_language::decode_rules;
use starpls_bazel::bzlmod::BcrClient;
use starpls_bazel::bzlmod::GeneratedRepoSpec;
use starpls_bazel::bzlmod::ModuleMetadata;
use starpls_bazel::bzlmod::ResolvedModuleVersion;
use starpls_bazel::client::BazelCLI;
use starpls_bazel::client::BazelClient;
use starpls_bazel::decode_builtins;
use starpls_bazel::APIContext;
use starpls_bazel::Builtins;
use starpls_common::Dialect;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_ide::Analysis;
use starpls_ide::AnalysisSnapshot;
use starpls_ide::Change;
use starpls_ide::InferenceOptions;
use starpls_ide::ModuleRegistry;

use crate::bazel::BazelContext;
use crate::config::ServerConfig;
use crate::debouncer::AnalysisDebouncer;
use crate::diagnostics::DiagnosticsManager;
use crate::document::dialect_and_api_context_for_workspace_path;
use crate::document::DefaultFileLoader;
use crate::document::DocumentChangeKind;
use crate::document::DocumentManager;
use crate::document::PathInterner;
use crate::event_loop::FetchExternalReposProgress;
use crate::event_loop::RefreshAllWorkspaceTargetsProgress;
use crate::event_loop::Task;
use crate::task_pool::TaskPool;
use crate::task_pool::TaskPoolHandle;

const BAZEL_INIT_ERR_MESSAGE: &str = "Failed to fetch Bazel configuration! Please check the language server logs for more details. Certain features may not work correctly until the underlying issue is fixed.";
const TARGETS_REFRESH_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_EXTERNAL_INDEXED_FILES: usize = 300;

pub(crate) struct BcrModuleRegistry(pub(crate) Arc<BcrClient>);

impl ModuleRegistry for BcrModuleRegistry {
    fn list_modules(&self) -> Vec<String> {
        self.0.list_modules()
    }

    fn module_metadata(&self, name: &str, allow_network: bool) -> Option<ModuleMetadata> {
        self.0.module_metadata(name, allow_network)
    }

    fn resolved_version(&self, name: &str) -> Option<ResolvedModuleVersion> {
        self.0.resolved_version(name)
    }

    fn extension_generated_repos(&self, bzl_file: &str, ext_name: &str) -> Vec<String> {
        self.0.extension_generated_repos(bzl_file, ext_name)
    }

    fn extension_generated_repo_specs(
        &self,
        bzl_file: &str,
        ext_name: &str,
    ) -> Vec<GeneratedRepoSpec> {
        self.0.extension_generated_repo_specs(bzl_file, ext_name)
    }
}

pub(crate) struct Server {
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) connection: Connection,
    pub(crate) req_queue: ReqQueue<(), ()>,
    pub(crate) task_pool_handle: TaskPoolHandle<Task>,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
    pub(crate) diagnostics_manager: DiagnosticsManager,
    pub(crate) analysis: Analysis,
    pub(crate) analysis_debouncer: AnalysisDebouncer,
    pub(crate) analysis_requested_for_files: Option<Vec<FileId>>,
    pub(crate) bazel_client: Arc<dyn BazelClient>,
    pub(crate) bcr_client: Arc<BcrClient>,
    pub(crate) loader: Arc<DefaultFileLoader>,
    pub(crate) pending_repos: FxHashSet<String>,
    pub(crate) pending_files: FxHashSet<FileId>,
    pub(crate) force_analysis_for_files: FxHashSet<FileId>,
    pub(crate) fetched_repos: FxHashSet<String>,
    pub(crate) is_fetching_repos: bool,
    pub(crate) is_refreshing_all_workspace_targets: bool,
    pub(crate) last_targets_refresh: Option<Instant>,
    pub(crate) targets_refresh_pending: bool,
    pub(crate) has_bazel_init_err: bool,
    pub(crate) is_reinitializing_bazel: bool,
    pub(crate) bzlmod_enabled: bool,
}

pub(crate) struct ServerSnapshot {
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) analysis_snapshot: AnalysisSnapshot,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
}

impl Server {
    pub(crate) fn new(connection: Connection, config: ServerConfig) -> anyhow::Result<Self> {
        let send_init_progress = config.has_work_done_progress_support();
        let init_token = lsp_types::NumberOrString::String("starpls/init".to_string());
        if send_init_progress {
            let _ = connection.sender.send(
                lsp_server::Notification::new(
                    <lsp_types::notification::Progress as lsp_types::notification::Notification>::METHOD
                        .to_string(),
                    lsp_types::ProgressParams {
                        token: init_token.clone(),
                        value: lsp_types::ProgressParamsValue::WorkDone(
                            lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                                title: "Initializing starpls".to_string(),
                                ..Default::default()
                            }),
                        ),
                    },
                )
                .into(),
            );
        }

        // Check if the user specified a path to the Bazel executable.
        let bazel_path = config
            .args
            .bazel_path
            .clone()
            .unwrap_or("bazel".to_string());

        debug!(
            "fetching Bazel configuration using Bazel executable at {:?}",
            bazel_path
        );

        // Determine Bazel configuration.
        let mut has_bazel_init_err = false;
        let bazel_client: Arc<dyn BazelClient> = Arc::new(BazelCLI::new(&bazel_path));
        let bazel_cx = match BazelContext::new(&*bazel_client) {
            Ok(cx) => cx,
            Err(err) => {
                has_bazel_init_err = true;
                error!("failed to initialize Bazel context: {}", err);
                Default::default()
            }
        };

        let server = Self::new_with_bazel_context(
            connection,
            config,
            bazel_client,
            bazel_cx,
            has_bazel_init_err,
        )?;

        if send_init_progress {
            let message = if has_bazel_init_err {
                BAZEL_INIT_ERR_MESSAGE
            } else {
                "Initialization complete"
            };
            let _ = server.connection.sender.send(
                lsp_server::Notification::new(
                    <lsp_types::notification::Progress as lsp_types::notification::Notification>::METHOD
                        .to_string(),
                    lsp_types::ProgressParams {
                        token: init_token,
                        value: lsp_types::ProgressParamsValue::WorkDone(
                            lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                                message: Some(message.to_string()),
                            }),
                        ),
                    },
                )
                .into(),
            );
        }

        Ok(server)
    }

    pub(crate) fn new_with_bazel_context(
        connection: Connection,
        config: ServerConfig,
        bazel_client: Arc<dyn BazelClient>,
        bazel_cx: BazelContext,
        mut has_bazel_init_err: bool,
    ) -> anyhow::Result<Self> {
        // Create the task pool for processing incoming requests.
        let (task_pool_sender, task_pool_receiver) = crossbeam_channel::unbounded();
        let task_pool = TaskPool::with_num_threads(task_pool_sender.clone(), 4)?;
        let task_pool_handle = TaskPoolHandle::new(task_pool_receiver, task_pool);

        // Query for all targets in the current workspace, to use for label completion.
        let targets = if config.args.enable_label_completions {
            debug!("querying for all targets in the current workspace");
            match bazel_client.query_all_workspace_targets() {
                Ok(targets) => {
                    debug!("successfully queried for all targets");
                    targets
                }
                Err(err) => {
                    error!("failed to query all workspace targets: {}", err);
                    has_bazel_init_err = true;
                    Default::default()
                }
            }
        } else {
            Default::default()
        };

        let path_interner = Arc::new(PathInterner::default());
        let external_output_base = bazel_cx.info.output_base.join("external");
        let loader = Arc::new(DefaultFileLoader::new(
            bazel_client.clone(),
            path_interner.clone(),
            bazel_cx.info.workspace.clone(),
            bazel_cx.info.workspace_name,
            external_output_base.clone(),
            task_pool_sender.clone(),
            bazel_cx.bzlmod_enabled,
        ));
        let mut analysis = Analysis::new(
            loader.clone(),
            InferenceOptions {
                infer_ctx_attributes: !config.args.inference_options.disable_infer_ctx_attributes,
                use_code_flow_analysis: config.args.inference_options.use_code_flow_analysis,
                ..Default::default()
            },
        );

        let mut builtins = load_bazel_builtins();
        if !config.args.stub_paths.is_empty() {
            let extra = crate::stubs::load_stub_builtins(&config.args.stub_paths);
            crate::stubs::merge_builtins(&mut builtins, extra);
        }
        analysis.set_all_workspace_targets(targets);
        analysis.set_builtin_defs(builtins, bazel_cx.rules);

        // Check for a prelude file. We skip verifying that `//tools/build_tools` is actually a package (i.e.
        // that it actually contains a `BUILD.bazel`) file for simplicity.
        if let Ok((prelude, contents)) = load_bazel_prelude(&bazel_cx.info.workspace) {
            info!("found prelude file at {:?}", prelude);
            let file_id = path_interner.intern_path(prelude);
            let mut change = Change::default();
            change.create_file(
                file_id,
                Dialect::Bazel,
                Some(FileInfo::Bazel {
                    api_context: APIContext::Bzl,
                    is_external: false,
                }),
                contents,
            );
            analysis.apply_change(change);
            analysis.set_bazel_prelude_file(file_id);
        }

        let workspace = bazel_cx.info.workspace.clone();
        let bcr_client = Arc::new(BcrClient::new(
            workspace.clone(),
            !config.args.disable_bcr_network,
        ));
        analysis.set_module_registry(Arc::new(BcrModuleRegistry(bcr_client.clone())));

        let disable_workspace_indexing = config.args.disable_workspace_indexing;
        let analysis_debounce_interval = config.args.analysis_debounce_interval;
        let server = Server {
            config: Arc::new(config),
            connection,
            req_queue: Default::default(),
            task_pool_handle,
            document_manager: Arc::new(RwLock::new(DocumentManager::new(
                path_interner,
                bazel_cx.info.workspace,
            ))),
            diagnostics_manager: Default::default(),
            analysis,
            analysis_debouncer: AnalysisDebouncer::new(
                Duration::from_millis(analysis_debounce_interval),
                task_pool_sender,
            ),
            analysis_requested_for_files: None,
            bazel_client,
            bcr_client,
            loader,
            pending_repos: Default::default(),
            pending_files: Default::default(),
            force_analysis_for_files: Default::default(),
            fetched_repos: Default::default(),
            is_fetching_repos: false,
            is_refreshing_all_workspace_targets: false,
            last_targets_refresh: None,
            targets_refresh_pending: false,
            has_bazel_init_err,
            is_reinitializing_bazel: false,
            bzlmod_enabled: bazel_cx.bzlmod_enabled,
        };

        if server.bzlmod_enabled && workspace.is_dir() {
            let initial_modules = fs::read_to_string(workspace.join("MODULE.bazel"))
                .map(|contents| extract_module_names_from_text(&contents))
                .unwrap_or_default();
            server.prefetch_bcr_metadata(initial_modules, Vec::new(), true);
        }

        if !disable_workspace_indexing && workspace.is_dir() {
            server.spawn_workspace_indexing(workspace, external_output_base);
        }

        if has_bazel_init_err {
            server.send_error_message(BAZEL_INIT_ERR_MESSAGE);
        }

        Ok(server)
    }

    pub(crate) fn snapshot(&self) -> ServerSnapshot {
        ServerSnapshot {
            config: self.config.clone(),
            analysis_snapshot: self.analysis.snapshot(),
            document_manager: Arc::clone(&self.document_manager),
        }
    }

    pub(crate) fn process_changes(&mut self) -> (Vec<FileId>, bool) {
        let mut change = Change::default();
        let mut document_manager = self.document_manager.write();
        let (has_opened_or_closed_documents, changes) = document_manager.take_changes();
        let changed_file_ids = changes.iter().map(|(file_id, _)| *file_id).collect();

        if changes.is_empty() && self.force_analysis_for_files.is_empty() {
            return (changed_file_ids, has_opened_or_closed_documents);
        }

        let mut prelude_file = None;

        for (file_id, change_kind) in changes {
            let document = match document_manager.get(file_id) {
                Some(document) => document,
                None => continue,
            };
            match change_kind {
                DocumentChangeKind::Create => {
                    if matches!(
                        document.info,
                        Some(FileInfo::Bazel {
                            api_context: APIContext::Prelude,
                            ..
                        })
                    ) {
                        prelude_file = Some(file_id)
                    }

                    change.create_file(
                        file_id,
                        document.dialect,
                        document.info.clone(),
                        document.contents.clone(),
                    );
                }
                DocumentChangeKind::Update => {
                    change.update_file(file_id, document.contents.clone());
                }
            }
        }

        drop(document_manager);

        // Apply the change to our analyzer. This will cancel any affected active Salsa operations.
        self.analysis.apply_change(change);
        if let Some(prelude_file) = prelude_file {
            self.analysis.set_bazel_prelude_file(prelude_file);
        }

        (changed_file_ids, true)
    }

    pub(crate) fn send_request<R: lsp_types::request::Request>(&mut self, params: R::Params) {
        let req = self
            .req_queue
            .outgoing
            .register(R::METHOD.to_string(), params, ());
        self.send(req.into());
    }

    pub(crate) fn complete_request(&mut self, resp: lsp_server::Response) {
        self.req_queue.outgoing.complete(resp.id);
    }

    pub(crate) fn send_notification<N: lsp_types::notification::Notification>(
        &self,
        params: N::Params,
    ) {
        let not = lsp_server::Notification::new(N::METHOD.to_string(), params);
        self.send(not.into());
    }

    pub(crate) fn send(&self, message: lsp_server::Message) {
        self.connection.sender.send(message).unwrap();
    }

    pub(crate) fn send_error_message(&self, message: &str) {
        self.send_notification::<lsp_types::notification::ShowMessage>(
            lsp_types::ShowMessageParams {
                message: message.to_string(),
                typ: lsp_types::MessageType::ERROR,
            },
        )
    }

    pub(crate) fn fetch_bazel_external_repos(&mut self) {
        let repos = mem::take(&mut self.pending_repos);
        let files = mem::take(&mut self.pending_files);
        let bazel_client = self.bazel_client.clone();
        let bzlmod_enabled = self.bzlmod_enabled;

        self.is_fetching_repos = true;
        self.fetched_repos.extend(repos.clone());
        self.task_pool_handle.spawn_with_sender(move |sender| {
            sender
                .send(Task::FetchExternalRepos(FetchExternalReposProgress::Begin(
                    repos.clone(),
                )))
                .unwrap();

            let mut failed_repos = vec![];

            for repo in &repos {
                debug!("fetching external repository \"@@{}\"", repo);
                if let Err(err) = if bzlmod_enabled {
                    bazel_client.fetch_repo(repo)
                } else {
                    bazel_client.null_query_external_repo_targets(repo)
                } {
                    failed_repos.push(repo.clone());
                    error!(
                        "failed to fetch external repository \"@@{}\": {}",
                        repo, err
                    );
                }
            }

            sender
                .send(Task::FetchExternalRepos(FetchExternalReposProgress::End(
                    files,
                    failed_repos,
                )))
                .unwrap();
        });
    }

    pub(crate) fn spawn_workspace_indexing(
        &self,
        workspace: PathBuf,
        external_output_base: PathBuf,
    ) {
        let bazel_client = self.bazel_client.clone();
        let bzlmod_enabled = self.bzlmod_enabled;
        self.task_pool_handle.spawn(move || {
            let mut files = collect_workspace_starlark_files(&workspace);
            let ws_count = files.len();
            if bzlmod_enabled && external_output_base.is_dir() {
                let ext_files =
                    collect_external_repo_bzl_files(&*bazel_client, &external_output_base);
                let ext_count = ext_files.len();
                files.extend(ext_files);
                info!(
                    "indexed {} workspace Starlark files and {} external .bzl/.scl files",
                    ws_count, ext_count
                );
            } else {
                info!("indexed {} workspace Starlark files", ws_count);
            }
            Task::WorkspaceFilesIndexed(files)
        });
    }

    pub(crate) fn retry_bazel_init(&mut self) {
        if !self.has_bazel_init_err || self.is_reinitializing_bazel {
            return;
        }
        self.is_reinitializing_bazel = true;
        if self.config.has_work_done_progress_support() {
            let token = lsp_types::NumberOrString::String("starpls/reinit".to_string());
            self.send_request::<lsp_types::request::WorkDoneProgressCreate>(
                lsp_types::WorkDoneProgressCreateParams {
                    token: token.clone(),
                },
            );
            self.send_notification::<lsp_types::notification::Progress>(
                lsp_types::ProgressParams {
                    token,
                    value: lsp_types::ProgressParamsValue::WorkDone(
                        lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                            title: "Re-initializing Bazel configuration".to_string(),
                            ..Default::default()
                        }),
                    ),
                },
            );
        }
        let bazel_client = self.bazel_client.clone();
        self.task_pool_handle.spawn(move || {
            let res = BazelContext::new(&*bazel_client).map_err(|err| err.to_string());
            Task::BazelReinitialized(Box::new(res))
        });
    }

    pub(crate) fn refresh_all_workspace_targets(&mut self) {
        if !self.config.args.enable_label_completions {
            return;
        }
        if self.is_refreshing_all_workspace_targets {
            self.targets_refresh_pending = true;
            return;
        }
        if self
            .last_targets_refresh
            .is_some_and(|t| t.elapsed() < TARGETS_REFRESH_COOLDOWN)
        {
            self.targets_refresh_pending = true;
            return;
        }

        self.targets_refresh_pending = false;
        self.last_targets_refresh = Some(Instant::now());
        let bazel_client = self.bazel_client.clone();

        self.is_refreshing_all_workspace_targets = true;
        self.task_pool_handle.spawn_with_sender(move |sender| {
            sender
                .send(Task::RefreshAllWorkspaceTargets(
                    RefreshAllWorkspaceTargetsProgress::Begin,
                ))
                .unwrap();

            let targets = match bazel_client.query_all_workspace_targets() {
                Ok(targets) => Some(targets),
                Err(err) => {
                    error!("failed to query all workspace targets: {}", err);
                    None
                }
            };

            sender
                .send(Task::RefreshAllWorkspaceTargets(
                    RefreshAllWorkspaceTargetsProgress::End(targets),
                ))
                .unwrap();
        });
    }

    pub(crate) fn prefetch_bcr_metadata(
        &self,
        module_names: Vec<String>,
        file_ids: Vec<FileId>,
        refresh_local: bool,
    ) {
        let bcr_client = self.bcr_client.clone();
        let bazel_client = self.bazel_client.clone();
        let bzlmod_enabled = self.bzlmod_enabled;
        self.task_pool_handle.spawn(move || {
            use rayon::prelude::*;

            bcr_client.refresh_module_index();
            if refresh_local {
                bcr_client.refresh_local_state(bzlmod_enabled.then_some(&*bazel_client));
                bcr_client.refresh_module_index();
            }

            if bcr_client.network_enabled() && !module_names.is_empty() {
                let unique: FxHashSet<String> = module_names.into_iter().collect();
                let list: Vec<String> = unique.into_iter().collect();
                list.into_par_iter().for_each(|name| {
                    let _ = bcr_client.module_metadata(&name, true);
                });
            }

            Task::BcrMetadataLoaded(file_ids)
        });
    }
}

pub(crate) fn extract_module_names_from_text(contents: &str) -> Vec<String> {
    use starpls_syntax::ast::AstNode;
    use starpls_syntax::ast::{self};

    let parse = starpls_syntax::parse_module(contents, &mut |_| {});
    let Some(module) = ast::Module::cast(parse.syntax()) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for stmt in module.statements() {
        let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
            continue;
        };
        let Some(ast::Expression::Name(callee)) = call.callee() else {
            continue;
        };
        let Some(callee_name) = callee.name() else {
            continue;
        };
        let target_kw = match callee_name.text() {
            "bazel_dep" => "name",
            "single_version_override"
            | "multiple_version_override"
            | "archive_override"
            | "git_override"
            | "local_path_override" => "module_name",
            _ => continue,
        };
        let Some(args) = call.arguments() else {
            continue;
        };
        for (idx, arg) in args.arguments().enumerate() {
            let expr = match arg {
                ast::Argument::Simple(s) if idx == 0 => s.expr(),
                ast::Argument::Keyword(kw)
                    if kw
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|n| n.text() == target_kw) =>
                {
                    kw.expr()
                }
                _ => None,
            };
            if let Some(ast::Expression::Literal(lit)) = expr {
                if let ast::LiteralKind::String(tok) = lit.kind() {
                    if let Some(val) = tok.value() {
                        if !val.is_empty() {
                            names.push(val.to_string());
                        }
                    }
                }
            }
        }
    }
    names
}

impl panic::RefUnwindSafe for ServerSnapshot {}

pub(crate) const MAX_INDEXED_FILES: usize = 5_000;
const MAX_INDEXED_FILE_BYTES: u64 = 1_048_576;

fn load_bazelignore(workspace: &Path) -> Vec<PathBuf> {
    let Ok(contents) = fs::read_to_string(workspace.join(".bazelignore")) else {
        return Vec::new();
    };
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| PathBuf::from(line.trim_end_matches('/')))
        .collect()
}

fn should_skip_dir(workspace: &Path, ignored: &[PathBuf], entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    if name.starts_with('.')
        || name.starts_with("bazel-")
        || name == "target"
        || name == "node_modules"
    {
        return true;
    }
    if let Ok(rel) = entry.path().strip_prefix(workspace) {
        if ignored.iter().any(|prefix| rel.starts_with(prefix)) {
            return true;
        }
    }
    false
}

fn collect_workspace_starlark_files(workspace: &Path) -> Vec<(PathBuf, String)> {
    let ignored = load_bazelignore(workspace);
    let mut files = Vec::new();

    let walker = walkdir::WalkDir::new(workspace)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !should_skip_dir(workspace, &ignored, entry));

    for entry in walker.flatten() {
        if files.len() >= MAX_INDEXED_FILES {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !matches!(
            dialect_and_api_context_for_workspace_path(workspace, path),
            Some((Dialect::Bazel, Some(_)))
        ) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() > MAX_INDEXED_FILE_BYTES {
            continue;
        }
        if let Ok(contents) = fs::read_to_string(path) {
            files.push((path.to_path_buf(), contents));
        }
    }

    files
}

fn collect_external_repo_bzl_files(
    bazel_client: &dyn BazelClient,
    external_output_base: &Path,
) -> Vec<(PathBuf, String)> {
    let Ok(mapping) = bazel_client.dump_repo_mapping("") else {
        return Vec::new();
    };
    let mut seen_repos = FxHashSet::default();
    let mut files = Vec::new();

    for (apparent, canonical) in mapping {
        if files.len() >= MAX_EXTERNAL_INDEXED_FILES {
            break;
        }
        if apparent.is_empty() || canonical.is_empty() || !seen_repos.insert(canonical.clone()) {
            continue;
        }
        let repo_dir = external_output_base.join(&canonical);
        if !repo_dir.is_dir() {
            continue;
        }
        let walker = walkdir::WalkDir::new(&repo_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 || !entry.file_type().is_dir() {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                !(name.starts_with('.')
                    || matches!(
                        name.as_ref(),
                        "private" | "internal" | "tests" | "test" | "examples" | "docs"
                    ))
            });
        for entry in walker.flatten() {
            if files.len() >= MAX_EXTERNAL_INDEXED_FILES {
                break;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("bzl" | "scl")
            ) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.len() > MAX_INDEXED_FILE_BYTES {
                continue;
            }
            if let Ok(contents) = fs::read_to_string(path) {
                files.push((path.to_path_buf(), contents));
            }
        }
    }

    files
}

pub(crate) fn load_bazel_builtins() -> Builtins {
    let data = include_bytes!("builtin/builtin.pb");

    // We want to crash if the bundled protobuf file is ever invalid.
    decode_builtins(&data[..]).expect("bug: invalid builtin.pb")
}

pub(crate) fn load_bazel_build_language(client: &dyn BazelClient) -> anyhow::Result<Builtins> {
    let build_language_output = client.build_language()?;
    decode_rules(&build_language_output)
}

fn load_bazel_prelude(workspace: impl AsRef<Path>) -> anyhow::Result<(PathBuf, String)> {
    let prelude = workspace.as_ref().join("tools/build_rules/prelude_bazel");
    let contents = fs::read_to_string(&prelude)?;
    Ok((prelude, contents))
}
