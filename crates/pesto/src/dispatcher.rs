use std::panic;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lsp_server::ErrorCode;
use lsp_server::Request;
use lsp_server::Response;
use pesto_ide::Cancelled;

use crate::buildifier::BuildifierInput;
use crate::convert;
use crate::document::DocumentStamp;
use crate::event_loop::Task;
use crate::handlers::requests;
use crate::server::Server;
use crate::server::ServerSnapshot;

#[derive(Debug)]
pub(crate) struct RequestWork {
    request: Request,
    generation: u64,
    origin: Option<DocumentStamp>,
    retried: bool,
    cancelled: Arc<AtomicBool>,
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

    fn run<T: serde::Serialize>(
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

    pub(crate) fn finish(self, server: &mut Server, response: Option<Response>) {
        // IDs may already have been reused after a cancellation.
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        server.pending.remove(&self.request.id);
        if self.generation == server.generation
            && let Some(response) = response
        {
            server.send(response.into());
            return;
        }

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
        );
        if read && !self.retried && self.origin == Self::origin(server, &self.request) {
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
        R::Params: serde::de::DeserializeOwned + Send + panic::UnwindSafe,
    {
        if let Some((work, params)) = self.parse::<R>() {
            let snapshot = self.server.snapshot();
            self.server
                .task_pool_handle
                .spawn(move || work.run(|| f(&snapshot, params)));
        }
        self
    }

    pub(crate) fn formatting(&mut self) -> &mut Self {
        if let Some((work, _)) = self.parse::<lsp_types::request::Formatting>() {
            let input = work
                .origin
                .and_then(|stamp| BuildifierInput::new(self.server, stamp.file_id));
            self.server
                .bg_task_pool
                .spawn(move || work.run(|| requests::formatting(input)));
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
