use std::sync::atomic::Ordering;
use std::time::Instant;

use crossbeam_channel::select;
use log::debug;
use lsp_server::Connection;
use lsp_types::InitializeParams;
use lsp_types::WorkDoneProgressCreateParams;
use pesto_bazel::APIContext;
use pesto_common::FileId;
use rustc_hash::FxHashSet;

use crate::commands::server::ServerCommand;
use crate::config::ServerConfig;
use crate::diagnostics::Diagnostics;
use crate::dispatcher::RequestDispatcher;
use crate::dispatcher::RequestWork;
use crate::extensions;
use crate::handlers::notifications;
use crate::handlers::requests;
use crate::server::Server;
use crate::server::TARGETS_REFRESH_COOLDOWN;

#[macro_export]
macro_rules! match_notification {
    (match $node:ident { $($tt:tt)* }) => { $crate::match_notification!(match ($node) { $($tt)* }) };

    (match ($node:expr) {
        $( if $path:path as $it:pat => $res:expr, )*
        _ => $catch_all:expr $(,)?
    }) => {{
        $( if let Some($it) = cast_notification::<$path>(&$node) { $res } else )*
        { $catch_all }
    }};
}

#[derive(Debug)]
pub(crate) enum FetchExternalReposProgress {
    Begin(FxHashSet<String>),
    End(FxHashSet<FileId>, Vec<String>),
}

#[derive(Debug)]
pub(crate) struct FetchExternalRepoRequest {
    pub(crate) file_id: FileId,
    pub(crate) repo: String,
}

#[derive(Debug)]
pub(crate) enum RefreshAllWorkspaceTargetsProgress {
    Begin,
    End(Option<Vec<String>>),
}

#[derive(Debug)]
pub(crate) enum Task {
    IndexStatus(u64, Option<(Vec<String>, bool)>),
    MappingRequested,
    MappingsLoaded(crate::document::MappingBatch),
    /// Release the diagnostic slot on every completion, even after cancellation.
    DiagnosticsReady(Option<Diagnostics>),
    LintReady(Diagnostics),
    /// No response means Salsa cancelled the request during analysis.
    ResponseReady(Box<RequestWork>, Option<lsp_server::Response>),
    /// Events from fetching external repositories.
    FetchExternalRepos(FetchExternalReposProgress),
    /// A request to fetch an external repository.
    FetchExternalRepoRequest(FetchExternalRepoRequest),
    /// Events from refreshing targets for the current workspace.
    RefreshAllWorkspaceTargets(RefreshAllWorkspaceTargetsProgress),
    /// Background-indexed Starlark files from the workspace.
    WorkspaceFilesIndexed(crate::server::IndexedFiles),
    /// BCR metadata / lockfile / mod-graph refresh completed.
    BcrMetadataRequested,
    BcrMetadataLoaded,
    /// Background retry of `BazelContext::new` completed.
    BazelReinitialized(Box<Result<crate::bazel::BazelContext, String>>),
    /// Live Bazel flag catalog refreshed from `bazel help flags-as-proto`.
    FlagCatalogRefreshed(pesto_bazel::bazel_flags::FlagCatalog),
    StubsRefreshed(pesto_bazel::Builtins),
}

#[derive(Debug)]
pub(crate) enum Event {
    TargetsRefreshDue,
    DiagnosticsDue,
    Message(lsp_server::Message),
    Task(Task),
}

pub(crate) fn process_connection(
    connection: Connection,
    args: ServerCommand,
    initialize_params: InitializeParams,
) -> anyhow::Result<()> {
    debug!("initializing state and starting event loop");
    let supports_virtual_builtins = initialize_params
        .initialization_options
        .as_ref()
        .and_then(|opts| opts.get("builtinVirtualDocs"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // A client per folder can still advertise the entire multi-root workspace.
    // Prefer its explicit root. Never reroute a second server to the first folder.
    #[allow(deprecated)]
    let root = initialize_params
        .root_uri
        .as_ref()
        .and_then(|uri| crate::convert::path_buf_from_url(uri).ok())
        .or_else(|| {
            let folders = initialize_params.workspace_folders.as_deref()?;
            match folders {
                [folder] => crate::convert::path_buf_from_url(&folder.uri).ok(),
                _ => None, // Multi-root clients launch each process in its own root.
            }
        });
    let config = ServerConfig {
        supports_workspace_index: initialize_params
            .initialization_options
            .as_ref()
            .and_then(|opts| opts.get("workspaceIndex"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        root,
        args,
        caps: initialize_params.capabilities,
        supports_virtual_builtins,
        bcr_cache_dir: None,
    };
    let server = Server::new(connection, config)?;
    server.run()
}

impl Server {
    pub(crate) fn run(mut self) -> anyhow::Result<()> {
        while let Some(event) = self.next_event() {
            if let Event::Message(lsp_server::Message::Request(req)) = &event
                && self.connection.handle_shutdown(req)?
            {
                break;
            }

            self.handle_event(event);
        }
        for (_, pending) in self.pending.drain() {
            pending.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn next_event(&self) -> Option<Event> {
        // A save during cooldown must trigger one trailing query even if
        // the client sends no more messages. In-flight queries handle their
        // own pending refresh on completion.
        let refresh = match self.last_targets_refresh {
            Some(last)
                if self.targets_refresh_pending && !self.is_refreshing_all_workspace_targets =>
            {
                crossbeam_channel::at(last + TARGETS_REFRESH_COOLDOWN)
            }
            _ => crossbeam_channel::never(),
        };
        let diagnostics = self.analysis_debouncer.timer();
        let event = select! {
            recv(diagnostics) -> _ => Some(Event::DiagnosticsDue),
            recv(refresh) -> _ => Some(Event::TargetsRefreshDue),
            recv(self.connection.receiver) -> req => req.ok().map(Event::Message),
            recv(self.task_pool_handle.receiver) -> task => Some(Event::Task(task.unwrap())),
        };
        event
    }

    pub(crate) fn handle_event(&mut self, event: Event) {
        match event {
            Event::TargetsRefreshDue => self.refresh_all_workspace_targets(),
            Event::DiagnosticsDue => {} // Admit diagnostic work below, after changes.
            Event::Message(lsp_server::Message::Request(req)) => {
                self.handle_request(req, false);
            }
            Event::Message(lsp_server::Message::Notification(not)) => {
                if let Err(err) = self.handle_notification(not) {
                    log::warn!("ignoring invalid notification: {err}");
                }
            }
            Event::Message(lsp_server::Message::Response(resp)) => {
                self.complete_request(resp);
            }
            Event::Task(task) => {
                self.handle_task(task);
            }
        }

        if !self.pending_repos.is_empty() && !self.is_fetching_repos {
            self.fetch_bazel_external_repos();
        }

        if let Some(files) = self.process_changes() {
            self.buildifier.invalidate(self.generation);
            self.analysis_debouncer.schedule(
                files,
                !self.force_analysis_for_files.is_empty(),
                Instant::now(),
            );
        }
        self.force_analysis_for_files.clear();
        self.admit_requests();
        self.update_diagnostics();
        self.schedule_index_status();
    }

    fn update_diagnostics(&mut self) {
        while let Some(file_id) = self.analysis_debouncer.next(Instant::now()) {
            let documents = self.document_manager.read();
            let Some(document) = documents.stamp(file_id) else {
                self.analysis_debouncer.completed();
                continue;
            };
            let registry_revision = documents
                .get(file_id)
                .filter(|doc| doc.info.api_context == APIContext::Module)
                .map(|_| self.analysis_debouncer.registry_revision);
            drop(documents);
            let generation = self.generation;
            let needs_lint = self.config.args.enable_buildifier_lint;
            let snapshot = self.analysis.snapshot();
            self.task_pool_handle.spawn(move || {
                let diagnostics = Diagnostics::collect(
                    &snapshot,
                    needs_lint,
                    generation,
                    document,
                    registry_revision,
                );
                Task::DiagnosticsReady(diagnostics.ok().flatten())
            });
            break;
        }
    }

    pub(crate) fn handle_request(&mut self, req: lsp_server::Request, retried: bool) {
        let enabled = self.config.supports_workspace_index;
        if enabled
            && matches!(
                req.method.as_str(),
                "pesto/workspaceStatus" | "pesto/retryWorkspace"
            )
        {
            let response = if !req.params.is_null() && !req.params.is_object() {
                lsp_server::Response::new_err(
                    req.id,
                    lsp_server::ErrorCode::InvalidParams as i32,
                    "Expected an object".into(),
                )
            } else if req.method == "pesto/workspaceStatus" {
                lsp_server::Response::new_ok(req.id, self.index_status())
            } else {
                self.retry_workspace();
                lsp_server::Response::new_ok(req.id, ())
            };
            self.send(response.into());
            return;
        }
        let mut dispatcher = RequestDispatcher::new(req, self, retried);
        if enabled {
            use crate::handlers::workspace;
            dispatcher
                .on::<extensions::Targets>(workspace::targets)
                .on::<extensions::TargetAtCursor>(workspace::target_at_cursor)
                .on::<extensions::ResolveLabel>(workspace::resolve_label)
                .on::<extensions::InferredType>(workspace::inferred_type)
                .on::<extensions::ExplainType>(workspace::explain_type);
        }
        dispatcher
            .on::<extensions::ShowSyntaxTree>(requests::show_syntax_tree)
            .on::<extensions::ShowHir>(requests::show_hir)
            .on::<extensions::VirtualDocument>(requests::virtual_document)
            .on::<lsp_types::request::CallHierarchyIncomingCalls>(requests::incoming_calls)
            .on::<lsp_types::request::CallHierarchyOutgoingCalls>(requests::outgoing_calls)
            .on::<lsp_types::request::CallHierarchyPrepare>(requests::prepare_call_hierarchy)
            .on::<lsp_types::request::CodeActionRequest>(requests::code_actions)
            .on::<lsp_types::request::CodeLensRequest>(requests::code_lens)
            .on::<lsp_types::request::Completion>(requests::completion)
            .on::<lsp_types::request::DocumentHighlightRequest>(requests::document_highlight)
            .on::<lsp_types::request::DocumentLinkRequest>(requests::document_links)
            .on::<lsp_types::request::DocumentSymbolRequest>(requests::document_symbols)
            .on::<lsp_types::request::ExecuteCommand>(requests::execute_command)
            .on::<lsp_types::request::FoldingRangeRequest>(requests::folding_ranges)
            .formatting()
            .on::<lsp_types::request::GotoDefinition>(requests::goto_definition)
            .on::<lsp_types::request::GotoDeclaration>(requests::goto_declaration)
            .on::<lsp_types::request::GotoTypeDefinition>(requests::goto_type_definition)
            .on::<lsp_types::request::HoverRequest>(requests::hover)
            .on::<lsp_types::request::InlayHintRequest>(requests::inlay_hints)
            .on::<lsp_types::request::LinkedEditingRange>(requests::linked_editing_range)
            .on::<lsp_types::request::PrepareRenameRequest>(requests::prepare_rename)
            .on::<lsp_types::request::References>(requests::find_references)
            .on::<lsp_types::request::Rename>(requests::rename)
            .on::<lsp_types::request::SelectionRangeRequest>(requests::selection_ranges)
            .on::<lsp_types::request::SemanticTokensFullRequest>(requests::semantic_tokens_full)
            .on::<lsp_types::request::SemanticTokensRangeRequest>(requests::semantic_tokens_range)
            .on::<lsp_types::request::SignatureHelpRequest>(requests::signature_help)
            .on::<lsp_types::request::WillRenameFiles>(requests::will_rename_files)
            .on::<lsp_types::request::WorkspaceSymbolRequest>(requests::workspace_symbols)
            .finish();
    }

    fn handle_notification(&mut self, not: lsp_server::Notification) -> anyhow::Result<()> {
        match_notification! {
            match not {
                if lsp_types::notification::Cancel as params => {
                    let id = match params.id {
                        lsp_types::NumberOrString::Number(id) => lsp_server::RequestId::from(id),
                        lsp_types::NumberOrString::String(id) => lsp_server::RequestId::from(id),
                    };
                    if let Some(pending) = self.pending.remove(&id) {
                        pending.store(true, Ordering::Relaxed);
                        self.requests.cancel(&id);
                        self.send(lsp_server::Response::new_err(
                            id,
                            lsp_server::ErrorCode::RequestCanceled as i32,
                            "cancelled by client".into(),
                        ).into());
                    }
                    Ok(())
                },
                if lsp_types::notification::DidOpenTextDocument as params => notifications::did_open_text_document(self, params),
                if lsp_types::notification::DidCloseTextDocument as params => notifications::did_close_text_document(self, params),
                if lsp_types::notification::DidChangeTextDocument as params => notifications::did_change_text_document(self, params),
                if lsp_types::notification::DidSaveTextDocument as params => notifications::did_save_text_document(self, params),
                if lsp_types::notification::DidChangeWatchedFiles as params => notifications::did_change_watched_files(self, params),
                _ => Ok(())
            }
        }
    }

    fn handle_task(&mut self, task: Task) {
        match task {
            Task::IndexStatus(rev, summary) => self.publish_index_status(rev, summary),
            Task::MappingRequested => {
                if let Some(job) = self.loader.take_mapping_job() {
                    self.bg_task_pool
                        .spawn(move || Task::MappingsLoaded(job.run()));
                }
            }
            Task::MappingsLoaded(batch) => {
                if self.loader.apply_mappings(batch) {
                    self.loader.prefetch_direct_dependencies();
                    self.analysis.invalidate_workspace_index();
                    self.workspace.changed();
                    self.start_external_indexing();
                    self.analysis.invalidate_type_inference();
                    self.force_analysis_for_files
                        .extend(self.document_manager.read().open_file_ids());
                }
            }
            Task::DiagnosticsReady(result) => {
                self.analysis_debouncer.completed();
                if let Some(result) = result {
                    result.publish(self);
                }
            }
            Task::LintReady(result) => result.publish(self),
            Task::ResponseReady(work, response) => {
                self.requests.completed(&work);
                work.finish(self, response);
            }
            Task::FetchExternalRepos(progress) => {
                let token = "FetchExternalRepos".to_string();
                let send_progress = self.config.has_work_done_progress_support();
                let work_done = match progress {
                    FetchExternalReposProgress::Begin(repos) => {
                        if send_progress {
                            self.send_request::<lsp_types::request::WorkDoneProgressCreate>(
                                WorkDoneProgressCreateParams {
                                    token: lsp_types::NumberOrString::String(token.clone()),
                                },
                            );
                        }

                        let mut repos = repos.into_iter().collect::<Vec<_>>();
                        repos.sort();

                        let mut title = "Fetching external repositories: ".to_string();
                        for (i, repo) in repos.into_iter().enumerate() {
                            if i > 0 {
                                title.push_str(", ");
                            }
                            title.push('"');
                            title.push_str(&repo);
                            title.push('"');
                        }

                        lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                            title,
                            ..Default::default()
                        })
                    }
                    FetchExternalReposProgress::End(files, failed_repos) => {
                        self.is_fetching_repos = false;
                        self.loader.clear_load_cache();
                        self.analysis.invalidate_type_inference();
                        self.force_analysis_for_files.extend(files);
                        let open_ids = self.document_manager.read().open_file_ids();
                        self.force_analysis_for_files.extend(open_ids);

                        // Fetching external repositories with `bazel query`, as in the case when bzlmod is disabled, often
                        // results in a non-zero exit code because of errors that we don't really care about. Therefore, to
                        // avoid noise, we only send an error message when fetching with `bazel fetch`, which is the case
                        // when bzlmod is enabled.
                        if !failed_repos.is_empty() && self.bzlmod_enabled {
                            self.send_error_message(&format!(
                                "Failed to fetch external repositories: {}. Please check the server logs for more details.",
                                failed_repos.join(", ")
                            ));
                        }

                        lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                            message: None,
                        })
                    }
                };

                if send_progress {
                    self.send_notification::<lsp_types::notification::Progress>(
                        lsp_types::ProgressParams {
                            token: lsp_types::NumberOrString::String(token),
                            value: lsp_types::ProgressParamsValue::WorkDone(work_done),
                        },
                    );
                }
            }
            Task::FetchExternalRepoRequest(FetchExternalRepoRequest { file_id, repo }) => {
                if self.bazel_ready && !self.fetched_repos.contains(&repo) {
                    if self.config.args.no_fetch {
                        self.workspace_status(
                            "partial",
                            &format!(
                                "Missing @@{repo}. Automatic repository fetching is disabled."
                            ),
                        );
                        self.fetched_repos.insert(repo);
                    } else {
                        self.pending_repos.insert(repo);
                        self.pending_files.insert(file_id);
                    }
                }
            }
            Task::RefreshAllWorkspaceTargets(progress) => {
                let token = "RefreshAllWorkspaceTargets";
                let send_progress = self.config.has_work_done_progress_support();
                let mut should_rerun = false;
                let work_done = match progress {
                    RefreshAllWorkspaceTargetsProgress::Begin => {
                        if send_progress {
                            self.send_request::<lsp_types::request::WorkDoneProgressCreate>(
                                WorkDoneProgressCreateParams {
                                    token: lsp_types::NumberOrString::String(token.to_string()),
                                },
                            );
                        }

                        lsp_types::WorkDoneProgress::Begin(lsp_types::WorkDoneProgressBegin {
                            title: "Refreshing Bazel targets".to_string(),
                            ..Default::default()
                        })
                    }
                    RefreshAllWorkspaceTargetsProgress::End(targets) => {
                        self.is_refreshing_all_workspace_targets = false;
                        // Only saves start a cooldown. Startup must not delay the first save.
                        if self.last_targets_refresh.is_some() {
                            self.last_targets_refresh = Some(Instant::now());
                        }
                        self.finish_targets(targets);
                        should_rerun = std::mem::take(&mut self.targets_refresh_pending);

                        lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                            message: None,
                        })
                    }
                };

                if send_progress {
                    self.send_notification::<lsp_types::notification::Progress>(
                        lsp_types::ProgressParams {
                            token: lsp_types::NumberOrString::String(token.to_string()),
                            value: lsp_types::ProgressParamsValue::WorkDone(work_done),
                        },
                    );
                }

                if should_rerun {
                    self.last_targets_refresh = None;
                    self.refresh_all_workspace_targets();
                }
            }
            Task::WorkspaceFilesIndexed(result) => self.apply_indexed_files(result),
            Task::BcrMetadataRequested => self.run_registry_batch(),
            Task::BcrMetadataLoaded => {
                if !self.registry_batch_finished() {
                    return;
                }
                // Registry updates do not invalidate reads in unrelated BUILD files.
                let documents = self.document_manager.read();
                let modules = documents.open_file_ids().into_iter().filter(|id| {
                    documents
                        .get(*id)
                        .is_some_and(|doc| doc.info.api_context == APIContext::Module)
                });
                self.analysis_debouncer.registry_changed(modules);
                drop(documents);
                if self.config.has_inlay_hint_refresh_support() {
                    self.send_request::<lsp_types::request::InlayHintRefreshRequest>(());
                }
            }
            Task::BazelReinitialized(res) => {
                let retry = self.initializing.needs_retry();
                let end_msg = if retry {
                    "Workspace configuration changed. Retrying.".to_string()
                } else {
                    match *res {
                        Ok(bazel_cx) => {
                            self.bazel_ready = true;
                            self.bzlmod_enabled = bazel_cx.bzlmod_enabled;
                            let workspace = bazel_cx.info.workspace.clone();
                            let external_output_base = bazel_cx.info.output_base.join("external");
                            self.workspace.root.clone_from(&workspace);
                            self.analysis.invalidate_workspace_index();
                            self.loader.update_workspace_info(
                                workspace.clone(),
                                bazel_cx.info.workspace_name,
                                external_output_base.clone(),
                                bazel_cx.bzlmod_enabled,
                            );
                            self.document_manager
                                .write()
                                .update_workspace(workspace.clone(), external_output_base.clone());
                            self.analysis.set_rule_defs(bazel_cx.rules);
                            self.loader.enable_background_mappings(false);
                            self.refresh_flag_catalog();
                            if self.bzlmod_enabled {
                                let names = std::fs::read_to_string(workspace.join("MODULE.bazel"))
                                    .map_or_default(|text| {
                                        crate::server::extract_module_names_from_text(&text)
                                    });
                                self.registry.request(names, true);
                            }
                            self.force_analysis_for_files
                                .extend(self.document_manager.read().open_file_ids());
                            self.start_initial_target_query();
                            self.spawn_repo_mapping_prefetch();
                            if !self.config.args.disable_workspace_indexing && workspace.is_dir() {
                                self.spawn_workspace_indexing(workspace, external_output_base);
                            }
                            self.workspace_status("ready", "Workspace configuration loaded.");
                            "Bazel configuration loaded".to_string()
                        }
                        Err(err) => {
                            self.workspace_status("failed", &format!("{err}. Using local analysis. Save a workspace configuration file to retry."));
                            "Bazel initialization failed".to_string()
                        }
                    }
                };
                if self.config.has_work_done_progress_support() {
                    self.send_notification::<lsp_types::notification::Progress>(
                        lsp_types::ProgressParams {
                            token: lsp_types::NumberOrString::String("pesto/reinit".to_string()),
                            value: lsp_types::ProgressParamsValue::WorkDone(
                                lsp_types::WorkDoneProgress::End(lsp_types::WorkDoneProgressEnd {
                                    message: Some(end_msg),
                                }),
                            ),
                        },
                    );
                }
                if retry {
                    self.retry_bazel_init();
                }
            }
            Task::StubsRefreshed(builtins) => {
                if self.refreshing_stubs.needs_retry() {
                    self.refresh_stubs();
                    return;
                }
                self.analysis.set_builtin_globals(builtins);
                self.workspace.changed();
                self.force_analysis_for_files
                    .extend(self.document_manager.read().open_file_ids());
            }
            Task::FlagCatalogRefreshed(catalog) => {
                if self.refreshing_flags.needs_retry() {
                    self.refresh_flag_catalog();
                    return;
                }
                self.analysis.set_flag_catalog(catalog);
                let rc_ids = self.document_manager.read().rc_file_ids();
                self.force_analysis_for_files.extend(rc_ids);
            }
        }
    }
}

fn cast_notification<R>(not: &lsp_server::Notification) -> Option<R::Params>
where
    R: lsp_types::notification::Notification,
    R::Params: serde::de::DeserializeOwned,
{
    if not.method == R::METHOD {
        serde_json::from_value(not.params.clone())
            .map_err(|err| {
                log::warn!("ignoring malformed {}: {err}", not.method);
            })
            .ok()
    } else {
        None
    }
}
