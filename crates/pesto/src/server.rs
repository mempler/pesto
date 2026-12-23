use std::fs;
use std::panic;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use log::debug;
use lsp_server::Connection;
use lsp_server::Outgoing;
use lsp_server::RequestId;
use parking_lot::RwLock;
use pesto_bazel::APIContext;
use pesto_bazel::Builtins;
use pesto_bazel::build_language::decode_rules;
use pesto_bazel::bzlmod::BcrClient;
use pesto_bazel::client::BazelCLI;
use pesto_bazel::client::BazelClient;
use pesto_bazel::decode_builtins;
use pesto_common::FileId;
use pesto_ide::Analysis;
use pesto_ide::AnalysisSnapshot;
use pesto_ide::Change;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::bazel::BazelContext;
use crate::config::ServerConfig;
use crate::config::Startup;
use crate::debouncer::AnalysisDebouncer;
use crate::dispatcher::RequestQueue;
use crate::document::DefaultFileLoader;
use crate::document::DocumentChangeKind;
use crate::document::DocumentManager;
use crate::document::PathInterner;
use crate::event_loop::Task;
use crate::task_pool::TaskPool;
use crate::task_pool::TaskPoolHandle;

mod index;
mod lifecycle;
mod progress;
mod registry;
mod repositories;
mod targets;

pub(crate) use index::IndexedFiles;
use lifecycle::BazelState;
use lifecycle::Refresh;
pub(crate) use registry::BcrModuleRegistry;

pub(crate) struct Server {
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) connection: Connection,
    outgoing: Outgoing<()>,
    pub(crate) pending: FxHashMap<RequestId, Arc<AtomicBool>>,
    pub(crate) generation: u64,
    index: index::Index,
    target_queries: targets::TargetQueries,
    pub(crate) workspace: index::WorkspaceState,
    pub(crate) task_pool_handle: TaskPoolHandle<Task>,
    bg_task_pool: TaskPool<Task>,
    pub(crate) buildifier: crate::buildifier::BuildifierSupervisor,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
    pub(crate) analysis: Analysis,
    pub(crate) analysis_debouncer: AnalysisDebouncer,
    pub(crate) requests: RequestQueue,
    bazel_client: Arc<dyn BazelClient>,
    pub(crate) registry: Arc<BcrModuleRegistry>,
    pub(crate) loader: Arc<DefaultFileLoader>,
    repos: repositories::Fetches,
    pub(crate) force_analysis_for_files: FxHashSet<FileId>,
    bazel: BazelState,
    refreshing_flags: Refresh,
    refreshing_stubs: Refresh,
    pub(crate) virtual_builtin_cache_dir: Arc<Path>,
}

impl Drop for Server {
    fn drop(&mut self) {
        for (_, pending) in self.pending.drain() {
            pending.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        debug!("inference {}", self.analysis.inference_stats());
        self.bazel_client.shutdown();
        self.registry.client.shutdown();
    }
}

pub(crate) struct ServerSnapshot {
    pub(crate) root: PathBuf,
    pub(crate) revision: u64,
    pub(crate) loader: Arc<DefaultFileLoader>,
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
    pub(crate) fn new(connection: Connection, startup: Startup) -> anyhow::Result<Self> {
        let config = startup.config;
        // Establish local identity and navigation without waiting for any subprocess.
        let local = BazelContext::local(match startup.root {
            Some(path) => path,
            None => std::env::current_dir()?,
        })?;
        let (client, bazel) = if startup.local_only {
            (BazelCLI::local_only(), BazelState::LocalOnly)
        } else {
            let client = BazelCLI::with_working_dir(&startup.bazel_path, &local.info.workspace)
                .with_startup_args(&startup.bazel_startup_args);
            (client, BazelState::Idle)
        };
        let mut server = Self::with_context(connection, config, Arc::new(client), local, bazel)?;
        if startup.local_only {
            server.workspace_status(
                "partial",
                "Local-only mode. Bazel and registry network access are disabled.",
            );
        } else {
            server.retry_bazel_init();
        }
        Ok(server)
    }

    #[cfg(test)]
    pub(crate) fn new_with_bazel_context(
        connection: Connection,
        config: ServerConfig,
        client: Arc<dyn BazelClient>,
        context: BazelContext,
    ) -> anyhow::Result<Self> {
        let bazel = BazelState::Ready {
            bzlmod: context.bzlmod_enabled,
        };
        Self::with_context(connection, config, client, context, bazel)
    }

    fn with_context(
        connection: Connection,
        config: ServerConfig,
        bazel_client: Arc<dyn BazelClient>,
        bazel_cx: BazelContext,
        bazel: BazelState,
    ) -> anyhow::Result<Self> {
        // Even a small host needs one slot each for interactive reads,
        // scans and diagnostics. Keep blocking I/O independent so a registry
        // request and a workspace walk still leave room for Bazel to start.
        let (task_pool_sender, task_pool_receiver) = crossbeam_channel::unbounded();
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        let req_threads = cores.clamp(3, 8);
        let task_pool = TaskPool::new(task_pool_sender.clone(), "cpu", req_threads)?;
        let bg_task_pool = TaskPool::new(task_pool_sender.clone(), "io", cores.clamp(3, 4))?;
        let task_pool_handle = TaskPoolHandle::new(task_pool_receiver, task_pool);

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
        loader.enable_background_mappings(!bazel.ready());
        let mut analysis = Analysis::new(
            Arc::<DefaultFileLoader>::clone(&loader),
            config.inference.clone(),
        );

        let builtins = crate::stubs::builtins_with_stubs(&config.stub_paths);
        analysis.set_builtin_defs(builtins, bazel_cx.rules);
        analysis.set_flag_catalog(bazel_cx.flag_catalog);

        crate::workspace::install_prelude(&mut analysis, &path_interner, &bazel_cx.info.workspace);

        let workspace = bazel_cx.info.workspace.clone();
        let bcr_client = Arc::new(match config.bcr_cache_dir.clone() {
            Some(cache_dir) => {
                BcrClient::with_cache_dir(workspace.clone(), cache_dir, config.bcr_network)
            }
            None => BcrClient::new(workspace.clone(), config.bcr_network),
        });
        let registry = Arc::new(BcrModuleRegistry::new(
            bcr_client,
            Some(task_pool_sender.clone()),
        ));
        analysis.set_module_registry(Arc::<BcrModuleRegistry>::clone(&registry));

        let config = Arc::new(config);
        let document_manager = Arc::new(RwLock::new(DocumentManager::new(
            path_interner,
            bazel_cx.info.workspace,
            external_output_base.clone(),
        )));
        let mut server = Self {
            config: Arc::clone(&config),
            connection,
            outgoing: lsp_server::ReqQueue::<(), ()>::default().outgoing,
            pending: Default::default(),
            generation: 0,
            index: index::Index::default(),
            target_queries: Default::default(),
            workspace: index::WorkspaceState::new(workspace.clone()),
            task_pool_handle,
            bg_task_pool,
            buildifier: crate::buildifier::BuildifierSupervisor::new(
                task_pool_sender,
                Arc::clone(&document_manager),
            )?,
            document_manager,
            analysis,
            analysis_debouncer: AnalysisDebouncer::new(config.analysis_debounce),
            requests: RequestQueue::new(req_threads),
            bazel_client,
            registry,
            loader,
            repos: Default::default(),
            force_analysis_for_files: Default::default(),
            bazel,
            refreshing_flags: Refresh::Idle,
            refreshing_stubs: Refresh::Idle,
            virtual_builtin_cache_dir: Arc::from(std::env::temp_dir().join("pesto-builtins")),
        };

        server.start_workspace_services(workspace, external_output_base);
        Ok(server)
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> ServerSnapshot {
        self.snapshot_with(self.analysis.snapshot())
    }

    pub(crate) fn snapshot_with(&self, analysis_snapshot: AnalysisSnapshot) -> ServerSnapshot {
        ServerSnapshot {
            root: self.workspace.root.clone(),
            revision: self.workspace.revision,
            loader: Arc::clone(&self.loader),
            workspace_index_pending: !self.index.local_complete,
            open_versions: self.document_manager.read().open_versions(),
            config: Arc::clone(&self.config),
            analysis_snapshot,
            document_manager: Arc::clone(&self.document_manager),
            virtual_builtin_cache_dir: Arc::clone(&self.virtual_builtin_cache_dir),
        }
    }

    fn recheck_open_files(&mut self) {
        self.force_analysis_for_files
            .extend(self.document_manager.read().open_file_ids());
    }

    pub(crate) fn process_changes(&mut self) -> Option<Vec<FileId>> {
        let mut change = Change::default();
        let mut document_manager = self.document_manager.write();
        let (sessions_changed, changes) = document_manager.take_changes();

        if changes.is_empty() && !sessions_changed && self.force_analysis_for_files.is_empty() {
            return None;
        }

        // Start from open documents. After debounce, a worker can exclude
        // published versions whose dependencies survived validation.
        self.generation += 1;
        let mut files = document_manager.open_file_ids();
        // The debouncer pops from the end. Check the latest edited buffer
        // first while retaining every open importer in this generation.
        if let Some((id, _)) = changes
            .iter()
            .rev()
            .find(|(id, _)| document_manager.stamp(*id).is_some())
            && let Some(index) = files.iter().position(|file| file == id)
        {
            let last = files.len() - 1;
            files.swap(index, last);
        }
        let mut prelude_file = None;
        for (file_id, change_kind) in &changes {
            // A new draft can arrive before the first local scan. Existing
            // files have their query evidence invalidated by Analysis.
            if self.config.query_targets
                && matches!(change_kind, DocumentChangeKind::Create)
                && document_manager.has_draft(*file_id)
                && let Some(package) = targets::main_package(
                    &self.workspace.root,
                    &document_manager.lookup_by_file_id(*file_id),
                )
            {
                self.analysis
                    .replace_package_targets(&[package], Vec::new());
            }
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
            self.workspace.changed();
            if let Some(prelude_file) = prelude_file {
                self.analysis.set_bazel_prelude_file(prelude_file);
            }
        }

        Some(files)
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

pub(crate) fn load_bazel_builtins() -> Builtins {
    let data = include_bytes!("builtin/builtin.pb");

    // We want to crash if the bundled protobuf file is ever invalid.
    decode_builtins(&data[..]).expect("bug: invalid builtin.pb")
}

pub(crate) fn load_bazel_build_language(client: &dyn BazelClient) -> anyhow::Result<Builtins> {
    let build_language_output = client.build_language()?;
    decode_rules(&build_language_output)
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
        let mut analysis = Analysis::new(loader, pesto_ide::InferenceOptions::default());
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
