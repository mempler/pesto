use std::collections::VecDeque;
use std::panic;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lsp_server::ErrorCode;
use lsp_server::Request;
use lsp_server::Response;
use lsp_types::request::Request as _;
use pesto_ide::Cancelled;
use pesto_ide::RequestClass;

use crate::buildifier::BuildifierInput;
use crate::buildifier::FORMAT_QUEUE_CAPACITY;
use crate::convert;
use crate::document::DocumentStamp;
use crate::event_loop::Task;
use crate::server::Server;
use crate::server::ServerSnapshot;

#[derive(Debug)]
pub(crate) struct RequestWork {
    request: Request,
    pub(crate) generation: u64,
    pub(crate) origin: Option<DocumentStamp>,
    retried: bool,
    pub(crate) cancelled: Arc<AtomicBool>,
}

impl RequestWork {
    fn new(server: &mut Server, request: Request, retried: bool) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        server
            .pending
            .insert(request.id.clone(), Arc::clone(&cancelled));
        Self {
            origin: Self::origin(server, &request),
            request,
            generation: server.generation,
            retried,
            cancelled,
        }
    }

    fn origin(server: &Server, request: &Request) -> Option<DocumentStamp> {
        let uri =
            serde_json::from_value(request.params.pointer("/textDocument/uri")?.clone()).ok()?;
        let path = convert::path_buf_from_url(&uri).ok()?;
        let documents = server.document_manager.read();
        documents.stamp(documents.lookup_by_path_buf(&path)?)
    }

    pub(crate) fn reject(self, server: &mut Server, reason: &str) {
        server.pending.remove(&self.request.id);
        server.send(
            Response::new_err(
                self.request.id,
                ErrorCode::RequestFailed as i32,
                reason.into(),
            )
            .into(),
        );
    }

    pub(crate) fn run<T: serde::Serialize>(
        self,
        f: impl FnOnce() -> anyhow::Result<T> + panic::UnwindSafe,
    ) -> Task {
        let response = if self.cancelled.load(Ordering::Relaxed) {
            None
        } else {
            let id = self.request.id.clone();
            match panic::catch_unwind(f) {
                Ok(Ok(result)) => Some(Response::new_ok(id, result)),
                Ok(Err(err)) if err.is::<Cancelled>() => None,
                Ok(Err(err)) => Some(Response::new_err(
                    id,
                    ErrorCode::RequestFailed as i32,
                    err.to_string(),
                )),
                Err(err) => {
                    let msg = err
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| err.downcast_ref::<&str>().copied())
                        .unwrap_or("unknown reason");
                    Some(Response::new_err(
                        id,
                        ErrorCode::RequestFailed as i32,
                        format!("request handler panicked: {msg}"),
                    ))
                }
            }
        };
        Task::ResponseReady(Box::new(self), response)
    }

    fn may_retry(&self, server: &Server) -> bool {
        // A newer dependency can invalidate a read while the client's position
        // is still current. Never repeat an edit or a command, even in this case.
        let read = matches!(
            self.request.method.as_str(),
            "textDocument/hover"
                | "textDocument/completion"
                | "textDocument/inlayHint"
                | "textDocument/definition"
                | "textDocument/declaration"
                | "textDocument/typeDefinition"
                | "textDocument/references"
                | "textDocument/documentSymbol"
                | "textDocument/documentHighlight"
                | "textDocument/signatureHelp"
                | "workspace/symbol"
                | "pesto/targets"
                | "pesto/targetAtCursor"
                | "pesto/resolveLabel"
                | "pesto/inferredType"
                | "pesto/explainType"
        );
        read && !self.retried && self.origin == Self::origin(server, &self.request)
    }

    pub(crate) fn finish(self, server: &mut Server, response: Option<Response>) {
        // IDs may already have been reused after a cancellation.
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        server.pending.remove(&self.request.id);
        // Buildifier formats only the captured buffer. A new workspace mapping
        // or a change to another file cannot invalidate that text edit.
        let current_format = self.request.method == lsp_types::request::Formatting::METHOD
            && self.origin == Self::origin(server, &self.request);
        if (self.generation == server.generation || current_format)
            && let Some(response) = response
        {
            server.send(response.into());
            return;
        }

        if self.may_retry(server) {
            server.handle_request(self.request, true);
            return;
        }
        server.send(
            Response::new_err(
                self.request.id,
                ErrorCode::ContentModified as i32,
                "workspace changed during request".into(),
            )
            .into(),
        );
    }
}

// Waiting jobs retain the request and its origin, never a Salsa snapshot.
// The coordinator starts a job only when there is a worker to run it.
type StartRequest = Box<dyn FnOnce(&Server, RequestWork) + Send>;

enum WaitingRequest {
    Client {
        work: RequestWork,
        start: StartRequest,
    },
    // At most one summary may wait or run. Capture the latest workspace
    // revision and snapshot when it reaches the front of the scan queue.
    IndexSummary,
}

impl RequestWork {
    fn class(&self) -> RequestClass {
        if matches!(
            self.request.method.as_str(),
            "workspace/symbol"
                | "pesto/targets"
                | "textDocument/codeLens"
                | "textDocument/documentLink"
                | "textDocument/documentSymbol"
                | "textDocument/foldingRange"
                | "textDocument/references"
                | "textDocument/semanticTokens/full"
                | "textDocument/semanticTokens/range"
                | "textDocument/inlayHint"
        ) {
            RequestClass::Scan
        } else {
            RequestClass::Interactive
        }
    }
}

pub(crate) struct RequestQueue {
    interactive: VecDeque<WaitingRequest>,
    scans: VecDeque<WaitingRequest>,
    interactive_turns: usize,
    running: usize,
    bulk_running: usize,
    limit: usize,
    format_outstanding: usize,
}

impl RequestQueue {
    const CAPACITY: usize = 64;
    const INTERACTIVE_RESERVE: usize = 8;
    const INTERACTIVE_BURST: usize = 3;

    pub(crate) fn new(workers: usize) -> Self {
        // The remaining worker runs a single diagnostic job. Keep at least
        // one request worker free of bulk scans for interactive reads.
        assert!(workers >= 3);
        Self {
            interactive: VecDeque::new(),
            scans: VecDeque::new(),
            interactive_turns: 0,
            running: 0,
            bulk_running: 0,
            limit: workers - 1,
            format_outstanding: 0,
        }
    }

    fn next_ready(&mut self) -> Option<WaitingRequest> {
        if self.running == self.limit {
            return None;
        }
        // Prefer short reads, but give a waiting scan at least every fourth
        // eligible slot. An interactive-only slot never consumes a turn.
        if self.bulk_running < self.limit - 1 && !self.scans.is_empty() {
            if self.interactive.is_empty() || self.interactive_turns >= Self::INTERACTIVE_BURST {
                self.interactive_turns = 0;
                return self.scans.pop_front();
            }
            self.interactive_turns += 1;
        }
        self.interactive.pop_front()
    }

    pub(crate) fn cancel(&mut self, id: &lsp_server::RequestId) {
        for queue in [&mut self.interactive, &mut self.scans] {
            queue.retain(
                |job| !matches!(job, WaitingRequest::Client { work, .. } if &work.request.id == id),
            );
        }
    }

    pub(crate) fn queue_index_summary(&mut self) {
        self.scans.push_back(WaitingRequest::IndexSummary);
    }

    fn client_queue_full(&self, capacity: usize) -> bool {
        // A single coalesced summary has its own slot. Only inspect the
        // bounded scan queue when the combined length reaches the limit.
        let waiting = self.interactive.len() + self.scans.len();
        waiting > capacity
            || (waiting == capacity
                && !self
                    .scans
                    .iter()
                    .any(|job| matches!(job, WaitingRequest::IndexSummary)))
    }

    fn started(&mut self, class: RequestClass) {
        self.running += 1;
        self.bulk_running += usize::from(class == RequestClass::Scan);
    }

    pub(crate) fn completed_scan(&mut self) {
        self.running -= 1;
        self.bulk_running -= 1;
    }

    pub(crate) fn completed(&mut self, work: &RequestWork) {
        // Formatting runs on the independent tool supervisor.
        if work.request.method == lsp_types::request::Formatting::METHOD {
            self.format_outstanding -= 1;
        } else if work.class() == RequestClass::Scan {
            self.completed_scan();
        } else {
            self.running -= 1;
        }
    }
}

impl Server {
    fn schedule_request(&mut self, work: RequestWork, start: StartRequest) {
        let bulk = work.class() == RequestClass::Scan;
        let capacity = if bulk {
            RequestQueue::CAPACITY - RequestQueue::INTERACTIVE_RESERVE
        } else {
            RequestQueue::CAPACITY
        };
        if self.requests.client_queue_full(capacity) {
            work.reject(
                self,
                "Pesto request queue is full. Retry after the current analysis.",
            );
            return;
        }
        let queue = if bulk {
            &mut self.requests.scans
        } else {
            &mut self.requests.interactive
        };
        queue.push_back(WaitingRequest::Client { work, start });
        self.admit_requests();
    }

    pub(crate) fn admit_requests(&mut self) {
        while let Some(job) = self.requests.next_ready() {
            let WaitingRequest::Client { mut work, start } = job else {
                self.requests.started(RequestClass::Scan);
                self.start_index_summary();
                continue;
            };
            if work.generation != self.generation {
                // Recheck the origin before creating a snapshot. A stale
                // edit must never run, even against a fresh snapshot.
                if !work.may_retry(self) {
                    work.finish(self, None);
                    continue;
                }
                work.generation = self.generation;
                work.retried = true;
            }
            self.requests.started(work.class());
            start(self, work);
        }
    }
}

pub(crate) struct RequestDispatcher<'a> {
    req: Option<Request>,
    server: &'a mut Server,
    retried: bool,
}

impl<'a> RequestDispatcher<'a> {
    pub(crate) fn new(req: Request, server: &'a mut Server, retried: bool) -> Self {
        Self {
            req: Some(req),
            server,
            retried,
        }
    }

    pub(crate) fn on<R>(
        &mut self,
        f: fn(&ServerSnapshot, R::Params) -> anyhow::Result<R::Result>,
    ) -> &mut Self
    where
        R: lsp_types::request::Request + 'static,
        R::Params: serde::de::DeserializeOwned + Send + panic::UnwindSafe + 'static,
    {
        if let Some((work, params)) = self.parse::<R>() {
            self.server.schedule_request(
                work,
                Box::new(move |server, work| {
                    let analysis = server
                        .analysis
                        .request_snapshot(work.class(), Arc::clone(&work.cancelled));
                    let snapshot = server.snapshot_with(analysis);
                    server
                        .task_pool_handle
                        .spawn(move || work.run(|| f(&snapshot, params)));
                }),
            );
        }
        self
    }

    pub(crate) fn formatting(&mut self) -> &mut Self {
        if let Some((work, _)) = self.parse::<lsp_types::request::Formatting>() {
            const OVERLOADED: &str =
                "Pesto formatter queue is full. Retry after formatting completes.";
            // Count the active job and completed results awaiting the owner,
            // in addition to jobs still queued on the formatter channel.
            if self.server.requests.format_outstanding > FORMAT_QUEUE_CAPACITY {
                work.reject(self.server, OVERLOADED);
                return self;
            }
            let input = work
                .origin
                .and_then(|stamp| BuildifierInput::new(self.server, stamp.file_id));
            match self.server.buildifier.format(work, input) {
                Ok(()) => self.server.requests.format_outstanding += 1,
                Err(work) => work.reject(self.server, OVERLOADED),
            }
        }
        self
    }

    pub(crate) fn finish(&mut self) {
        if let Some(req) = self.req.take() {
            self.server.send(
                Response::new_err(
                    req.id,
                    ErrorCode::MethodNotFound as i32,
                    format!("method not found: {}", req.method),
                )
                .into(),
            );
        }
    }

    fn parse<R: lsp_types::request::Request>(&mut self) -> Option<(RequestWork, R::Params)> {
        if self.req.as_ref()?.method != R::METHOD {
            return None;
        }
        let req = self.req.take()?;
        match serde_json::from_value(req.params.clone()) {
            Ok(params) => Some((RequestWork::new(self.server, req, self.retried), params)),
            Err(err) => {
                self.server.send(
                    Response::new_err(req.id, ErrorCode::InvalidParams as i32, err.to_string())
                        .into(),
                );
                None
            }
        }
    }
}
