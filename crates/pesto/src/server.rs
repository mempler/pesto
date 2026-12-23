use std::fs;
use std::mem;
use std::panic;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use log::debug;
use log::error;
use log::info;
use lsp_server::Connection;
use lsp_server::Outgoing;
use lsp_server::RequestId;
use parking_lot::RwLock;
use pesto_bazel::APIContext;
use pesto_bazel::Builtins;
use pesto_bazel::build_language::decode_rules;
use pesto_bazel::bzlmod::BcrClient;
use pesto_bazel::bzlmod::GeneratedRepoSpec;
use pesto_bazel::bzlmod::ModuleMetadata;
use pesto_bazel::bzlmod::ResolvedModuleVersion;
use pesto_bazel::client::BazelCLI;
use pesto_bazel::client::BazelClient;
use pesto_bazel::decode_builtins;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_ide::Analysis;
use pesto_ide::AnalysisSnapshot;
use pesto_ide::Change;
use pesto_ide::InferenceOptions;
use pesto_ide::ModuleRegistry;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::bazel::BazelContext;
use crate::config::ServerConfig;
use crate::debouncer::AnalysisDebouncer;
use crate::document::DefaultFileLoader;
use crate::document::DocumentChangeKind;
use crate::document::DocumentManager;
use crate::document::PathInterner;
use crate::document::api_context_for_workspace_path;
use crate::event_loop::FetchExternalReposProgress;
use crate::event_loop::RefreshAllWorkspaceTargetsProgress;
use crate::event_loop::Task;
use crate::task_pool::TaskPool;
use crate::task_pool::TaskPoolHandle;

const BAZEL_INIT_ERR_MESSAGE: &str = "Failed to fetch Bazel configuration! Please check the language server logs for more details. Certain features may not work correctly until the underlying issue is fixed.";
pub(crate) const TARGETS_REFRESH_COOLDOWN: Duration = Duration::from_secs(5);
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
    pub(crate) outgoing: Outgoing<()>,
    pub(crate) pending: FxHashMap<RequestId, Arc<AtomicBool>>,
    pub(crate) generation: u64,
    pub(crate) index_run: u64,
    pub(crate) workspace_index_pending: bool,
    pub(crate) task_pool_handle: TaskPoolHandle<Task>,
    pub(crate) bg_task_pool: TaskPool<Task>,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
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
    pub(crate) virtual_builtin_cache_dir: Arc<Path>,
}

pub(crate) struct ServerSnapshot {
    pub(crate) workspace_index_pending: bool,
    pub(crate) open_versions: FxHashMap<FileId, i32>,
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) analysis_snapshot: AnalysisSnapshot,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
    pub(crate) virtual_builtin_cache_dir: Arc<Path>,
}

impl ServerSnapshot {
    pub(crate) fn virtual_path_for_uri(&self, uri: &lsp_types::Uri) -> Option<String> {
        if let Some(vp) = crate::convert::virtual_path_from_url(uri) {
            return Some(vp);
        }
        let path = crate::convert::path_buf_from_url(uri).ok()?;
        let rel = path
            .strip_prefix(self.virtual_builtin_cache_dir.as_ref())
            .ok()?;
        let mut segments = Vec::new();
        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(s) => segments.push(s.to_str()?.to_string()),
                _ => return None,
            }
        }
        (!segments.is_empty()).then(|| segments.join("/"))
    }

    pub(crate) fn materialize_virtual_builtin(
        &self,
        virtual_path: &str,
        contents: &str,
    ) -> Option<PathBuf> {
        let mut target = self.virtual_builtin_cache_dir.to_path_buf();
        for seg in virtual_path.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
                return None;
            }
            target.push(seg);
        }
        let needs_write = match fs::read_to_string(&target) {
            Ok(existing) => existing != contents,
            Err(_) => true,
        };
        if needs_write {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).ok()?;
            }
            if target.exists() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o644));
                }
            }
            fs::write(&target, contents).ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o444));
            }
        }
        Some(target)
    }
}

impl Server {
    pub(crate) fn new(connection: Connection, config: ServerConfig) -> anyhow::Result<Self> {
        let send_init_progress = config.has_work_done_progress_support();
        let init_token = lsp_types::NumberOrString::String("pesto/init".to_string());
        if send_init_progress {
            let _ = connection.sender.send(
                lsp_server::Notification::new(
                    <lsp_types::notification::Progress as lsp_types::notification::Notification>::METHOD
                        .to_string(),
                    lsp_types::ProgressParams {
                        token: init_token.clone(),
                        value: lsp_types::ProgressParamsValue::WorkDone(
                            lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                                title: "Initializing pesto".to_string(),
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
            .unwrap_or_else(|| "bazel".to_string());

        debug!("fetching Bazel configuration using Bazel executable at {bazel_path:?}");

        // Determine Bazel configuration.
        let mut has_bazel_init_err = false;
        let bazel_client: Arc<dyn BazelClient> = Arc::new(BazelCLI::new(&bazel_path));
        let bazel_cx = match BazelContext::new_without_flags(&*bazel_client) {
            Ok(cx) => cx,
            Err(err) => {
                has_bazel_init_err = true;
                error!("failed to initialize Bazel context: {err}");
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

        if !has_bazel_init_err {
            server.refresh_flag_catalog();
        }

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
        // Create separate pools for interactive LSP requests and blocking background I/O.
        let (task_pool_sender, task_pool_receiver) = crossbeam_channel::unbounded();
        let req_threads = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 8));
        let task_pool = TaskPool::with_num_threads(task_pool_sender.clone(), req_threads)?;
        let bg_task_pool = TaskPool::with_num_threads(task_pool_sender.clone(), 4)?;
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
                    error!("failed to query all workspace targets: {err}");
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
            Arc::clone(&bazel_client),
            Arc::clone(&path_interner),
            bazel_cx.info.workspace.clone(),
            bazel_cx.info.workspace_name,
            external_output_base.clone(),
            task_pool_sender.clone(),
            bazel_cx.bzlmod_enabled,
        ));
        let loader_copy = Arc::clone(&loader);
        let mut analysis = Analysis::new(
            loader_copy,
            InferenceOptions {
                infer_ctx_attributes: !config.args.inference_options.disable_infer_ctx_attributes,
                use_code_flow_analysis: !config.args.inference_options.disable_code_flow_analysis,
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
        analysis.set_flag_catalog(bazel_cx.flag_catalog);

        // Check for a prelude file. We skip verifying that `//tools/build_tools` is actually a package (i.e.
        // that it actually contains a `BUILD.bazel`) file for simplicity.
        if let Ok((prelude, contents)) = load_bazel_prelude(&bazel_cx.info.workspace) {
            info!("found prelude file at {}", prelude.display());
            let file_id = path_interner.intern_path(prelude);
            let mut change = Change::default();
            change.create_file(
                file_id,
                FileInfo {
                    api_context: APIContext::Bzl,
                    is_external: false,
                },
                contents,
            );
            analysis.apply_change(change);
            analysis.set_bazel_prelude_file(file_id);
        }

        let workspace = bazel_cx.info.workspace.clone();
        let bcr_client = Arc::new(match config.bcr_cache_dir.clone() {
            Some(cache_dir) => BcrClient::with_cache_dir(
                workspace.clone(),
                cache_dir,
                !config.args.disable_bcr_network,
            ),
            None => BcrClient::new(workspace.clone(), !config.args.disable_bcr_network),
        });
        analysis.set_module_registry(Arc::new(BcrModuleRegistry(Arc::clone(&bcr_client))));

        let disable_workspace_indexing = config.args.disable_workspace_indexing;
        let analysis_debounce_interval = config.args.analysis_debounce_interval;
        let mut server = Self {
            config: Arc::new(config),
            connection,
            outgoing: lsp_server::ReqQueue::<(), ()>::default().outgoing,
            pending: Default::default(),
            generation: 0,
            index_run: 0,
            workspace_index_pending: true,
            task_pool_handle,
            bg_task_pool,
            document_manager: Arc::new(RwLock::new(DocumentManager::new(
                path_interner,
                bazel_cx.info.workspace,
                external_output_base.clone(),
            ))),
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
            virtual_builtin_cache_dir: Arc::from(std::env::temp_dir().join("pesto-builtins")),
        };

        if server.bzlmod_enabled && workspace.is_dir() {
            let initial_modules = fs::read_to_string(workspace.join("MODULE.bazel"))
                .map_or_default(|contents| extract_module_names_from_text(&contents));
            server.prefetch_bcr_metadata(initial_modules, Vec::new(), true);
            server.spawn_repo_mapping_prefetch();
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
            workspace_index_pending: self.workspace_index_pending,
            open_versions: self.document_manager.read().open_versions(),
            config: Arc::clone(&self.config),
            analysis_snapshot: self.analysis.snapshot(),
            document_manager: Arc::clone(&self.document_manager),
            virtual_builtin_cache_dir: Arc::clone(&self.virtual_builtin_cache_dir),
        }
    }

    pub(crate) fn process_changes(&mut self) -> (Vec<FileId>, bool) {
        let mut change = Change::default();
        let mut document_manager = self.document_manager.write();
        let (sessions_changed, changes) = document_manager.take_changes();

        if changes.is_empty() && !sessions_changed && self.force_analysis_for_files.is_empty() {
            return (Vec::new(), false);
        }

        // Without reverse load edges any open document can depend on the input
        // that just changed. Reject older work, then schedule all open importers.
        self.generation += 1;
        let files = document_manager.open_file_ids();
        let mut prelude_file = None;
        for (file_id, change_kind) in &changes {
            if matches!(change_kind, DocumentChangeKind::Remove) {
                change.remove_file(*file_id);
                continue;
            }
            let Some(document) = document_manager.get(*file_id) else {
                continue;
            };
            if matches!(change_kind, DocumentChangeKind::Create) {
                if document.info.api_context == APIContext::Prelude {
                    prelude_file = Some(*file_id);
                }
                change.create_file(*file_id, document.info.clone(), document.contents.clone());
            } else {
                change.update_file(*file_id, document.contents.clone());
            }
        }
        drop(document_manager);

        if !changes.is_empty() {
            // Apply the change to our analyzer. This will cancel any affected active Salsa operations.
            self.analysis.apply_change(change);
            if let Some(prelude_file) = prelude_file {
                self.analysis.set_bazel_prelude_file(prelude_file);
            }
        }

        let should_analyze = !files.is_empty();
        (files, should_analyze)
    }

    pub(crate) fn send_request<R: lsp_types::request::Request>(&mut self, params: R::Params) {
        let req = self.outgoing.register(R::METHOD.to_string(), params, ());
        self.send(req.into());
    }

    pub(crate) fn complete_request(&mut self, resp: lsp_server::Response) {
        self.outgoing.complete(resp.id);
    }

    pub(crate) fn send_notification<N: lsp_types::notification::Notification>(
        &self,
        params: N::Params,
    ) {
        let not = lsp_server::Notification::new(N::METHOD.to_string(), params);
        self.send(not.into());
    }

    pub(crate) fn send(&self, message: lsp_server::Message) {
        let _ = self.connection.sender.send(message);
    }

    pub(crate) fn send_error_message(&self, message: &str) {
        self.send_notification::<lsp_types::notification::ShowMessage>(
            lsp_types::ShowMessageParams {
                message: message.to_string(),
                typ: lsp_types::MessageType::ERROR,
            },
        );
    }

    pub(crate) fn fetch_bazel_external_repos(&mut self) {
        let repos = mem::take(&mut self.pending_repos);
        let files = mem::take(&mut self.pending_files);
        let bazel_client = Arc::clone(&self.bazel_client);
        let bzlmod_enabled = self.bzlmod_enabled;

        self.is_fetching_repos = true;
        self.fetched_repos.extend(repos.clone());
        self.bg_task_pool.spawn_with_sender(move |sender| {
            let _ = sender.send(Task::FetchExternalRepos(FetchExternalReposProgress::Begin(
                repos.clone(),
            )));

            let failed_repos = if bzlmod_enabled {
                let repo_list: Vec<String> = repos.iter().cloned().collect();
                debug!("fetching external repositories: {repo_list:?}");
                let failed = bazel_client.fetch_repos(&repo_list);
                for repo in &failed {
                    error!("failed to fetch external repository \"@@{repo}\"");
                }
                failed
            } else {
                let mut failed = Vec::new();
                for repo in &repos {
                    debug!("fetching external repository \"@@{repo}\"");
                    if let Err(err) = bazel_client.null_query_external_repo_targets(repo) {
                        failed.push(repo.clone());
                        error!("failed to fetch external repository \"@@{repo}\": {err}");
                    }
                }
                failed
            };

            let _ = sender.send(Task::FetchExternalRepos(FetchExternalReposProgress::End(
                files,
                failed_repos,
            )));
        });
    }

    pub(crate) fn spawn_repo_mapping_prefetch(&self) {
        if !self.bzlmod_enabled {
            return;
        }
        let bazel_client = Arc::clone(&self.bazel_client);
        self.bg_task_pool.spawn_with_sender(move |_| {
            let Ok(root_mapping) = bazel_client.dump_repo_mapping("") else {
                return;
            };
            let mut seen = FxHashSet::default();
            let canonical_repos: Vec<String> = root_mapping
                .into_values()
                .filter(|repo| !repo.is_empty() && seen.insert(repo.clone()))
                .collect();
            if !canonical_repos.is_empty() {
                bazel_client.prefetch_repo_mappings(&canonical_repos);
            }
        });
    }

    pub(crate) fn spawn_workspace_indexing(
        &mut self,
        workspace: PathBuf,
        external_output_base: PathBuf,
    ) {
        self.workspace_index_pending = true;
        self.index_run += 1;
        let run = self.index_run;
        let bazel_client = Arc::clone(&self.bazel_client);
        let bzlmod_enabled = self.bzlmod_enabled;
        self.bg_task_pool.spawn(move || {
            let (mut files, complete) = collect_workspace_starlark_files(&workspace);
            let ws_count = files.len();
            if bzlmod_enabled && external_output_base.is_dir() {
                let ext_files = collect_external_repo_bzl_files(
                    &*bazel_client,
                    &workspace,
                    &external_output_base,
                );
                let ext_count = ext_files.len();
                files.extend(ext_files);
                info!(
                    "indexed {ws_count} workspace Starlark files and {ext_count} external .bzl/.scl files"
                );
            } else {
                info!("indexed {ws_count} workspace Starlark files");
            }
            Task::WorkspaceFilesIndexed { run, files, complete }
        });
    }

    pub(crate) fn retry_bazel_init(&mut self) {
        if !self.has_bazel_init_err || self.is_reinitializing_bazel {
            return;
        }
        self.is_reinitializing_bazel = true;
        if self.config.has_work_done_progress_support() {
            let token = lsp_types::NumberOrString::String("pesto/reinit".to_string());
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
        let bazel_client = Arc::clone(&self.bazel_client);
        self.bg_task_pool.spawn(move || {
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
        let bazel_client = Arc::clone(&self.bazel_client);

        self.is_refreshing_all_workspace_targets = true;
        self.bg_task_pool.spawn_with_sender(move |sender| {
            let _ = sender.send(Task::RefreshAllWorkspaceTargets(
                RefreshAllWorkspaceTargetsProgress::Begin,
            ));

            let targets = match bazel_client.query_all_workspace_targets() {
                Ok(targets) => Some(targets),
                Err(err) => {
                    error!("failed to query all workspace targets: {err}");
                    None
                }
            };

            let _ = sender.send(Task::RefreshAllWorkspaceTargets(
                RefreshAllWorkspaceTargetsProgress::End(targets),
            ));
        });
    }

    pub(crate) fn refresh_flag_catalog(&self) {
        let bazel_client = Arc::clone(&self.bazel_client);
        self.bg_task_pool.spawn(move || {
            let catalog = crate::bazel::fetch_flag_catalog(&*bazel_client);
            Task::FlagCatalogRefreshed(catalog)
        });
    }

    pub(crate) fn prefetch_bcr_metadata(
        &self,
        module_names: Vec<String>,
        file_ids: Vec<FileId>,
        refresh_local: bool,
    ) {
        let bcr_client = Arc::clone(&self.bcr_client);
        let bazel_client = Arc::clone(&self.bazel_client);
        let bzlmod_enabled = self.bzlmod_enabled;
        self.bg_task_pool.spawn(move || {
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
    use pesto_syntax::ast;
    use pesto_syntax::ast::AstNode;

    let parse = pesto_syntax::parse_module(contents, &mut |_| {});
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
            if let Some(ast::Expression::Literal(lit)) = expr
                && let ast::LiteralKind::String(tok) = lit.kind()
                && let Some(val) = tok.value()
                && !val.is_empty()
            {
                names.push(val.to_string());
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
    if let Ok(rel) = entry.path().strip_prefix(workspace)
        && ignored.iter().any(|prefix| rel.starts_with(prefix))
    {
        return true;
    }
    false
}

fn collect_workspace_starlark_files(workspace: &Path) -> (Vec<(PathBuf, String)>, bool) {
    let mut complete = true;
    let ignored = load_bazelignore(workspace);
    let mut files = Vec::new();

    let walker = walkdir::WalkDir::new(workspace)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !should_skip_dir(workspace, &ignored, entry));

    for entry in walker {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if api_context_for_workspace_path(workspace, path).is_none() {
            continue;
        }
        if files.len() >= MAX_INDEXED_FILES {
            complete = false;
            break;
        }
        if !entry
            .metadata()
            .is_ok_and(|metadata| metadata.len() <= MAX_INDEXED_FILE_BYTES)
        {
            complete = false;
            continue;
        }
        match fs::read_to_string(path) {
            Ok(contents) => files.push((path.to_path_buf(), contents)),
            Err(_) => complete = false,
        }
    }

    (files, complete)
}

fn collect_external_repo_bzl_files(
    bazel_client: &dyn BazelClient,
    workspace: &Path,
    external_output_base: &Path,
) -> Vec<(PathBuf, String)> {
    let Ok(mapping) = bazel_client.dump_repo_mapping("") else {
        return Vec::new();
    };
    let canonical_workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut seen_repos = FxHashSet::default();
    let mut files = Vec::new();

    for (apparent, canonical) in mapping {
        if files.len() >= MAX_EXTERNAL_INDEXED_FILES {
            break;
        }
        if apparent.is_empty()
            || canonical.is_empty()
            || canonical == "_main"
            || canonical == "__main__"
            || !seen_repos.insert(canonical.clone())
        {
            continue;
        }
        let repo_dir = external_output_base.join(&canonical);
        if !repo_dir.is_dir() {
            continue;
        }
        let canon_repo_dir = repo_dir.canonicalize().unwrap_or_else(|_| repo_dir.clone());
        if !canonical_workspace.as_os_str().is_empty()
            && canon_repo_dir.starts_with(&canonical_workspace)
        {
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
                let canon_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                files.push((canon_path, contents));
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

#[cfg(test)]
mod builtin_audit_tests {
    use super::*;

    #[test]
    fn test_audit_builtin_pb_type_refs() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let loader = Arc::new(DefaultFileLoader::new(
            Arc::new(BazelCLI::default()),
            Arc::new(PathInterner::default()),
            PathBuf::from("/workspace"),
            None,
            PathBuf::from("/output_base/external"),
            tx,
            true,
        ));
        let mut analysis = Analysis::new(loader, InferenceOptions::default());
        analysis.set_builtin_defs(load_bazel_builtins(), Builtins::default());
        let unresolved = analysis.audit_builtin_type_refs();
        assert!(
            unresolved.is_empty(),
            "found {} unresolved builtin type refs:\n{}",
            unresolved.len(),
            unresolved.join("\n")
        );
    }
}
