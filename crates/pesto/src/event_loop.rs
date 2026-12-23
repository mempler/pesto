use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crossbeam_channel::select;
use lsp_types::notification::Notification as _;
use lsp_types::request::Request as _;
use pesto_bazel::APIContext;
use pesto_common::FileId;
use rustc_hash::FxHashSet;

use crate::diagnostics::Diagnostics;
use crate::dispatcher::RequestDispatcher;
use crate::dispatcher::RequestWork;
use crate::extensions;
use crate::handlers::notifications;
use crate::handlers::requests;
use crate::server::Server;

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
    pub(crate) generation: u64,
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
    MappingFailed(u64),
    MappingsLoaded(crate::document::MappingBatch),
    /// Release the diagnostic slot on every completion, even after cancellation.
    DiagnosticsReady {
        generation: u64,
        unchanged: FxHashSet<FileId>,
        result: Option<Diagnostics>,
    },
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

impl Server {
    pub(crate) fn run(mut self) -> anyhow::Result<()> {
        while let Some(event) = self.next_event() {
            match event {
                Event::Message(lsp_server::Message::Request(req))
                    if req.method == lsp_types::request::Shutdown::METHOD =>
                {
                    return self.shutdown(req.id);
                }
                Event::Message(lsp_server::Message::Notification(note))
                    if note.method == lsp_types::notification::Exit::METHOD =>
                {
                    anyhow::bail!("received exit before shutdown");
                }
                event => self.handle_event(event),
            }
        }
        Ok(())
    }

    fn shutdown(self, id: lsp_server::RequestId) -> anyhow::Result<()> {
        // Release the workspace and cancel workers before waiting for exit.
        // Only the transport remains live to reject requests already in flight.
        let sender = self.connection.sender.clone();
        let receiver = self.connection.receiver.clone();
        let pending = self.pending.keys().cloned().collect::<Vec<_>>();
        drop(self);
        for request_id in pending {
            sender.send(
                lsp_server::Response::new_err(
                    request_id,
                    lsp_server::ErrorCode::RequestCanceled as i32,
                    "server shutting down".into(),
                )
                .into(),
            )?;
        }
        sender.send(lsp_server::Response::new_ok(id, ()).into())?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match receiver.recv_deadline(deadline)? {
                lsp_server::Message::Notification(note)
                    if note.method == lsp_types::notification::Exit::METHOD =>
                {
                    return Ok(());
                }
                lsp_server::Message::Request(req) => sender.send(
                    lsp_server::Response::new_err(
                        req.id,
                        lsp_server::ErrorCode::InvalidRequest as i32,
                        "server has shut down".into(),
                    )
                    .into(),
                )?,
                // A late cancellation or progress acknowledgement cannot restart work.
                _ => {}
            }
        }
    }

    fn next_event(&self) -> Option<Event> {
        let refresh = self.target_refresh_timer();
        let diagnostics = self.analysis_debouncer.timer();
        let event = select! {
            recv(diagnostics) -> _ => Some(Event::DiagnosticsDue),
            recv(refresh) -> _ => Some(Event::TargetsRefreshDue),
            recv(self.connection.receiver) -> req => req.ok().map(Event::Message),
            recv(self.task_pool_handle.receiver) -> task => task.ok().map(Event::Task),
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

        self.start_pending_fetches();

        if let Some(files) = self.process_changes() {
            self.buildifier.invalidate(self.generation);
            for &file in &self.force_analysis_for_files {
                self.analysis_debouncer.invalidate(file);
            }
            self.analysis_debouncer.schedule(
                files,
                !self.force_analysis_for_files.is_empty(),
                Instant::now(),
            );
        }
        self.force_analysis_for_files.clear();
        self.schedule_index_status();
        self.admit_requests();
        self.update_diagnostics();
    }

    fn update_diagnostics(&mut self) {
        let documents = self.document_manager.read();
        let Some((document, candidates)) = self
            .analysis_debouncer
            .next_job(Instant::now(), |id| documents.stamp(id))
        else {
            return;
        };
        let registry_revision = document
            .and_then(|stamp| documents.get(stamp.file_id))
            .filter(|doc| doc.info.api_context == APIContext::Module)
            .map(|_| self.analysis_debouncer.registry_revision);
        drop(documents);
        let generation = self.generation;
        let needs_lint = self.config.buildifier_lint;
        let snapshot = self.analysis.snapshot();
        self.task_pool_handle.spawn(move || {
            let result = document.and_then(|stamp| {
                Diagnostics::collect(&snapshot, needs_lint, generation, stamp, registry_revision)
                    .ok()
                    .flatten()
            });
            let unchanged = if candidates.is_empty() {
                FxHashSet::default()
            } else {
                snapshot
                    .reusable_diagnostics(candidates)
                    .unwrap_or_default()
            };
            Task::DiagnosticsReady {
                generation,
                unchanged,
                result,
            }
        });
    }

    pub(crate) fn handle_request(&mut self, req: lsp_server::Request, retried: bool) {
        let enabled = self.config.client.workspace_index;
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
            Task::MappingRequested => self.start_mapping_job(),
            Task::MappingFailed(generation) => self.mapping_failed(generation),
            Task::MappingsLoaded(batch) => self.apply_mappings(batch),
            Task::DiagnosticsReady {
                generation,
                unchanged,
                result,
            } => {
                self.analysis_debouncer.completed();
                if generation == self.generation && !unchanged.is_empty() {
                    self.analysis_debouncer.skip_unchanged(&unchanged);
                }
                if let Some(result) = result {
                    result.publish(self);
                }
            }
            Task::LintReady(result) => result.publish(self),
            Task::ResponseReady(work, response) => {
                self.requests.completed(&work);
                work.finish(self, response);
            }
            Task::FetchExternalRepos(progress) => self.fetch_progress(progress),
            Task::FetchExternalRepoRequest(request) => self.request_repo(request),
            Task::RefreshAllWorkspaceTargets(progress) => self.target_query_progress(progress),
            Task::WorkspaceFilesIndexed(result) => self.apply_indexed_files(result),
            Task::BcrMetadataRequested => self.run_registry_batch(),
            Task::BcrMetadataLoaded => self.publish_registry_batch(),
            Task::BazelReinitialized(res) => self.finish_bazel_init(*res),
            Task::StubsRefreshed(builtins) => self.finish_stubs(builtins),
            Task::FlagCatalogRefreshed(catalog) => self.finish_flag_catalog(catalog),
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
