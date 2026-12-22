use std::path::PathBuf;

use crossbeam_channel::select;
use log::debug;
use lsp_server::Connection;
use lsp_types::InitializeParams;
use lsp_types::WorkDoneProgressCreateParams;
use pesto_common::FileId;
use rustc_hash::FxHashSet;

use crate::commands::server::ServerCommand;
use crate::config::ServerConfig;
use crate::convert;
use crate::dispatcher::RequestDispatcher;
use crate::document::DocumentSource;
use crate::extensions;
use crate::handlers::notifications;
use crate::handlers::requests;
use crate::server::Server;
use crate::server::ServerSnapshot;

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
    AnalysisRequested(Vec<FileId>),
    /// A new set of diagnostics has been processed and is ready for forwarding.
    DiagnosticsReady(Vec<(FileId, Vec<lsp_types::Diagnostic>)>),
    /// A request has been evaluated and its response is ready.
    ResponseReady(lsp_server::Response),
    /// Retry a previously failed request (e.g. due to Salsa cancellation).
    Retry(lsp_server::Request),
    /// Events from fetching external repositories.
    FetchExternalRepos(FetchExternalReposProgress),
    /// A request to fetch an external repository.
    FetchExternalRepoRequest(FetchExternalRepoRequest),
    /// Events from refreshing targets for the current workspace.
    RefreshAllWorkspaceTargets(RefreshAllWorkspaceTargetsProgress),
    /// Background-indexed Starlark files from the workspace.
    WorkspaceFilesIndexed(Vec<(PathBuf, String)>),
    /// BCR metadata / lockfile / mod-graph refresh completed.
    BcrMetadataLoaded(Vec<FileId>),
    /// Background retry of `BazelContext::new` completed.
    BazelReinitialized(Box<Result<crate::bazel::BazelContext, String>>),
    /// Live Bazel flag catalog refreshed from `bazel help flags-as-proto`.
    FlagCatalogRefreshed(pesto_bazel::bazel_flags::FlagCatalog),
}

#[derive(Debug)]
pub(crate) enum Event {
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
    let config = ServerConfig {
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
                return Ok(());
            }

            self.handle_event(event)?;
        }
        Ok(())
    }

    fn next_event(&self) -> Option<Event> {
        let event = select! {
            recv(self.connection.receiver) -> req => req.ok().map(Event::Message),
            recv(self.task_pool_handle.receiver) -> task => Some(Event::Task(task.unwrap())),
        };
        event
    }

    fn handle_event(&mut self, event: Event) -> anyhow::Result<()> {
        match event {
            Event::Message(lsp_server::Message::Request(req)) => {
                self.register_and_handle_request(req);
            }
            Event::Message(lsp_server::Message::Notification(not)) => {
                self.handle_notification(not)?;
            }
            Event::Message(lsp_server::Message::Response(resp)) => {
                self.complete_request(resp);
            }
            Event::Task(task) => {
                self.handle_task(task);

                while let Ok(task) = self.task_pool_handle.receiver.try_recv() {
                    self.handle_task(task);
                }
            }
        }

        if !self.pending_repos.is_empty() && !self.is_fetching_repos {
            self.fetch_bazel_external_repos();
        }

        // Update our diagnostics if a triggering event (e.g. document open/close/change) occured.
        // This is done asynchronously, so any new diagnostics resulting from this won't be seen until the next turn
        // of the event loop.
        let (changed_file_ids, should_request_analysis) = self.process_changes();
        let mut files_to_update = Vec::new();
        if should_request_analysis {
            self.analysis_requested_for_files = None;
            self.analysis_debouncer
                .sender
                .send(changed_file_ids)
                .unwrap();
        } else if let Some(file_ids) = self.analysis_requested_for_files.take() {
            files_to_update.extend(file_ids);
        }
        files_to_update.extend(self.force_analysis_for_files.drain());
        if !files_to_update.is_empty() {
            self.update_diagnostics(files_to_update);
        }

        let changed_file_ids = self.diagnostics_manager.take_changes();

        for file_id in changed_file_ids {
            let document_manager = self.document_manager.read();
            // Only send diagnostics for currently open editors.
            let Some(DocumentSource::Editor(version)) = document_manager
                .get(file_id)
                .map(|document| document.source)
            else {
                continue;
            };
            let diagnostics = self
                .diagnostics_manager
                .get_diagnostics(file_id)
                .cloned()
                .collect::<Vec<_>>();
            let path = document_manager.lookup_by_file_id(file_id);
            let uri = convert::url_from_path_buf(path).unwrap();

            drop(document_manager);

            self.send_notification::<lsp_types::notification::PublishDiagnostics>(
                lsp_types::PublishDiagnosticsParams {
                    uri,
                    diagnostics,
                    version: Some(version),
                },
            );
        }

        Ok(())
    }

    fn update_diagnostics(&mut self, file_ids: Vec<FileId>) {
        let mut seen = FxHashSet::default();
        let open_file_ids: Vec<FileId> = {
            let dm = self.document_manager.read();
            file_ids
                .into_iter()
                .filter(|id| seen.insert(*id) && dm.is_open(*id))
                .collect()
        };
        if open_file_ids.is_empty() {
            return;
        }
        let snapshot = self.snapshot();
        self.task_pool_handle.spawn(move || {
            let mut res = Vec::new();

            // Query the database for diagnostics for each file and convert them to an LSP-compatible format.
            for file_id in open_file_ids {
                match collect_diagnostics(&snapshot, file_id) {
                    Ok(Some(diagnostics)) => res.push((file_id, diagnostics)),
                    Ok(None) => continue,
                    Err(_) => break,
                }
            }

            Task::DiagnosticsReady(res)
        });
    }

    fn register_and_handle_request(&mut self, req: lsp_server::Request) {
        self.req_queue.incoming.register(req.id.clone(), ());
        self.handle_request(req);
    }

    fn handle_request(&mut self, req: lsp_server::Request) {
        RequestDispatcher::new(req, self)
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
            .on::<lsp_types::request::Formatting>(requests::formatting)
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
            Task::AnalysisRequested(file_ids) => self.analysis_requested_for_files = Some(file_ids),
            Task::DiagnosticsReady(diagnostics) => {
                for (file_id, diagnostics) in diagnostics {
                    self.diagnostics_manager
                        .set_diagnostics(file_id, diagnostics);
                }
            }
            Task::ResponseReady(resp) => {
                self.respond(resp);
            }
            Task::Retry(req) => self.handle_request(req),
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
                if !self.fetched_repos.contains(&repo) {
                    self.pending_repos.insert(repo);
                    self.pending_files.insert(file_id);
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
                            title: "Refreshing all workspace targets".to_string(),
                            ..Default::default()
                        })
                    }
                    RefreshAllWorkspaceTargetsProgress::End(targets) => {
                        self.is_refreshing_all_workspace_targets = false;
                        self.last_targets_refresh = Some(std::time::Instant::now());
                        if let Some(targets) = targets {
                            self.analysis.set_all_workspace_targets(targets);
                        }
                        if self.targets_refresh_pending {
                            self.targets_refresh_pending = false;
                            should_rerun = true;
                        }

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
            Task::WorkspaceFilesIndexed(files) => {
                let mut document_manager = self.document_manager.write();
                for (path, contents) in files {
                    document_manager.load_disk_file(path, contents);
                }
            }
            Task::BcrMetadataLoaded(file_ids) => {
                self.force_analysis_for_files.extend(file_ids);
                if self.config.has_inlay_hint_refresh_support() {
                    self.send_request::<lsp_types::request::InlayHintRefreshRequest>(());
                }
            }
            Task::BazelReinitialized(res) => {
                self.is_reinitializing_bazel = false;
                let end_msg = match *res {
                    Ok(bazel_cx) => {
                        self.has_bazel_init_err = false;
                        self.bzlmod_enabled = bazel_cx.bzlmod_enabled;
                        let workspace = bazel_cx.info.workspace.clone();
                        let external_output_base = bazel_cx.info.output_base.join("external");
                        self.loader.update_workspace_info(
                            workspace.clone(),
                            bazel_cx.info.workspace_name,
                            external_output_base.clone(),
                            bazel_cx.bzlmod_enabled,
                        );
                        self.document_manager
                            .write()
                            .update_workspace(workspace.clone(), external_output_base.clone());
                        let mut builtins = crate::server::load_bazel_builtins();
                        if !self.config.args.stub_paths.is_empty() {
                            let extra =
                                crate::stubs::load_stub_builtins(&self.config.args.stub_paths);
                            crate::stubs::merge_builtins(&mut builtins, extra);
                        }
                        self.analysis.set_builtin_defs(builtins, bazel_cx.rules);
                        self.analysis.set_flag_catalog(bazel_cx.flag_catalog);
                        self.last_targets_refresh = None;
                        self.refresh_all_workspace_targets();
                        self.spawn_repo_mapping_prefetch();
                        if !self.config.args.disable_workspace_indexing && workspace.is_dir() {
                            self.spawn_workspace_indexing(workspace, external_output_base);
                        }
                        "Bazel configuration recovered".to_string()
                    }
                    Err(err) => {
                        log::error!("failed to re-initialize Bazel context: {err}");
                        "Bazel re-initialization failed".to_string()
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
            }
            Task::FlagCatalogRefreshed(catalog) => {
                self.analysis.set_flag_catalog(catalog);
                let rc_ids = self.document_manager.read().rc_file_ids();
                self.force_analysis_for_files.extend(rc_ids);
            }
        }
    }

    fn respond(&mut self, resp: lsp_server::Response) {
        if self.req_queue.incoming.complete(&resp.id).is_some() {
            self.connection.sender.send(resp.into()).unwrap();
        }
    }
}

fn cast_notification<R>(not: &lsp_server::Notification) -> Option<R::Params>
where
    R: lsp_types::notification::Notification,
    R::Params: serde::de::DeserializeOwned,
{
    if not.method == R::METHOD {
        let params = serde_json::from_value(not.params.clone()).expect("invalid JSON");
        Some(params)
    } else {
        None
    }
}

fn collect_diagnostics(
    snapshot: &ServerSnapshot,
    file_id: FileId,
) -> Result<Option<Vec<lsp_types::Diagnostic>>, pesto_ide::Cancelled> {
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };

    // Get the diagnostics for the current path. If the operation was cancelled, unwind early to the caller.
    let diagnostics = snapshot.analysis_snapshot.diagnostics(file_id)?;

    // Convert the diagnostics. This includes translating text offsets into `(line, column)` format.
    let mut out = diagnostics
        .into_iter()
        .filter_map(|diagnostic| convert::lsp_diagnostic_from_native(diagnostic, line_index))
        .collect::<Vec<_>>();
    out.extend(collect_buildifier_diagnostics(snapshot, file_id));
    Ok(Some(out))
}

fn collect_buildifier_diagnostics(
    snapshot: &ServerSnapshot,
    file_id: FileId,
) -> Vec<lsp_types::Diagnostic> {
    use std::io::Write;
    use std::process::Command;
    use std::process::Stdio;

    if !snapshot.config.args.enable_buildifier_lint {
        return Vec::new();
    }
    let (path, contents, api_context) = {
        let dm = snapshot.document_manager.read();
        let Some(doc) = dm.get(file_id) else {
            return Vec::new();
        };
        let path = dm.lookup_by_file_id(file_id);
        let api_context = doc.info.api_context.clone();
        (path, doc.contents.clone(), api_context)
    };
    let file_type = match api_context {
        pesto_bazel::APIContext::Build => "build",
        pesto_bazel::APIContext::Bzl
        | pesto_bazel::APIContext::Scl
        | pesto_bazel::APIContext::Prelude => "bzl",
        pesto_bazel::APIContext::Module => "module",
        pesto_bazel::APIContext::Workspace => "workspace",
        pesto_bazel::APIContext::Bazelrc | pesto_bazel::APIContext::Bazeliskrc => {
            return Vec::new();
        }
        _ => "default",
    };
    let buildifier_bin = snapshot
        .config
        .args
        .buildifier_path
        .as_deref()
        .unwrap_or("buildifier");
    let Ok(mut child) = Command::new(buildifier_bin)
        .args([
            "-mode=check",
            "-lint=warn",
            "-format=json",
            "-type",
            file_type,
            "-path",
            &path.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(contents.as_bytes());
    }
    let Ok(output) = child.wait_with_output() else {
        return Vec::new();
    };
    let Ok(stdout) = String::from_utf8(output.stdout) else {
        return Vec::new();
    };
    parse_buildifier_warnings(&stdout)
}

fn parse_buildifier_warnings(json: &str) -> Vec<lsp_types::Diagnostic> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut diags = Vec::new();
    let Some(files) = val.get("files").and_then(|v| v.as_array()) else {
        return diags;
    };
    for file in files {
        let Some(warnings) = file.get("warnings").and_then(|v| v.as_array()) else {
            continue;
        };
        for w in warnings {
            let Some(message) = w.get("message").and_then(|v| v.as_str()) else {
                continue;
            };
            let start_line = w
                .get("start")
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .saturating_sub(1) as u32;
            let start_col = w
                .get("start")
                .and_then(|s| s.get("column"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .saturating_sub(1) as u32;
            let end_line = w
                .get("end")
                .and_then(|s| s.get("line"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| u64::from(start_line + 1))
                .saturating_sub(1) as u32;
            let end_col = w
                .get("end")
                .and_then(|s| s.get("column"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(|| u64::from(start_col + 1))
                .saturating_sub(1) as u32;
            let code = w
                .get("category")
                .and_then(|v| v.as_str())
                .map(|s| lsp_types::NumberOrString::String(s.to_string()));
            diags.push(lsp_types::Diagnostic {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: start_line,
                        character: start_col,
                    },
                    end: lsp_types::Position {
                        line: end_line,
                        character: end_col,
                    },
                },
                severity: Some(lsp_types::DiagnosticSeverity::WARNING),
                code,
                source: Some("buildifier".to_string()),
                message: message.to_string(),
                ..Default::default()
            });
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::parse_buildifier_warnings;

    #[test]
    fn test_parse_buildifier_warnings() {
        let sample = r#"{
            "success": false,
            "files": [
                {
                    "filename": "BUILD.bazel",
                    "formatted": false,
                    "valid": true,
                    "warnings": [
                        {
                            "start": {"line": 2, "column": 5, "offset": 10},
                            "end": {"line": 2, "column": 12, "offset": 17},
                            "category": "unsorted-dict-items",
                            "message": "Dictionary items are out of their lexicographical order."
                        }
                    ]
                }
            ]
        }"#;
        let diags = parse_buildifier_warnings(sample);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].source.as_deref(), Some("buildifier"));
        assert_eq!(diags[0].range.start.line, 1);
        assert_eq!(diags[0].range.start.character, 4);
        assert_eq!(diags[0].range.end.line, 1);
        assert_eq!(diags[0].range.end.character, 11);
        assert_eq!(
            diags[0].code,
            Some(lsp_types::NumberOrString::String(
                "unsorted-dict-items".to_string()
            ))
        );
    }
}
