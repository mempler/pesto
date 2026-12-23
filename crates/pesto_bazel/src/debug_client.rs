use std::collections::HashMap;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::anyhow;
use anyhow::bail;
use prost::Message;

use crate::starlark_debugging::Breakpoint;
use crate::starlark_debugging::ContinueExecutionRequest;
use crate::starlark_debugging::DebugEvent;
use crate::starlark_debugging::DebugRequest;
use crate::starlark_debugging::EvaluateRequest;
use crate::starlark_debugging::Frame;
use crate::starlark_debugging::GetChildrenRequest;
use crate::starlark_debugging::ListFramesRequest;
use crate::starlark_debugging::PauseThreadRequest;
use crate::starlark_debugging::SetBreakpointsRequest;
use crate::starlark_debugging::StartDebuggingRequest;
use crate::starlark_debugging::Stepping;
use crate::starlark_debugging::Value;
use crate::starlark_debugging::debug_event;
use crate::starlark_debugging::debug_request;

const MAX_DELIMITED_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes a protobuf message prefixed with its base-128 unsigned varint length,
/// matching Java protobuf's `writeDelimitedTo`.
pub fn write_delimited_message<M: Message>(writer: &mut impl Write, msg: &M) -> io::Result<()> {
    let encoded = msg.encode_length_delimited_to_vec();
    writer.write_all(&encoded)?;
    writer.flush()
}

/// Reads a protobuf message prefixed with its base-128 unsigned varint length,
/// matching Java protobuf's `parseDelimitedFrom`.
/// Returns `Ok(None)` on a clean EOF before the first length byte.
pub fn read_delimited_message<M: Message + Default>(
    reader: &mut impl Read,
) -> io::Result<Option<M>> {
    let mut len: usize = 0;
    let mut shift: u32 = 0;
    let mut byte = [0u8; 1];

    loop {
        if reader.read(&mut byte)? == 0 {
            if shift == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated varint length prefix",
            ));
        }
        let b = byte[0];
        if shift >= 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint length prefix overflow",
            ));
        }
        len |= ((b & 0x7f) as usize) << shift;
        if (b & 0x80) == 0 {
            break;
        }
        shift += 7;
    }

    if len > MAX_DELIMITED_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("delimited protobuf message too large: {len} bytes"),
        ));
    }

    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let msg = M::decode(&buf[..]).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(msg))
}

#[derive(Debug)]
pub enum DebugServerEvent {
    Event(DebugEvent),
    Disconnected(Option<String>),
}

pub struct StarlarkDebugClient {
    writer: Mutex<TcpStream>,
    shutdown: TcpStream,
    next_seq: AtomicI64,
    pending: Arc<Mutex<HashMap<i64, mpsc::Sender<DebugEvent>>>>,
    closed: Arc<AtomicBool>,
}

impl StarlarkDebugClient {
    /// Connects to a running Bazel Starlark debug server, retrying until `timeout`
    /// elapses or `should_abort()` returns true.
    pub fn connect_with_retry(
        host: &str,
        port: u16,
        timeout: Duration,
        should_abort: impl Fn() -> bool,
    ) -> anyhow::Result<(Self, mpsc::Receiver<DebugServerEvent>)> {
        let addr_str = format!("{host}:{port}");
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow!("invalid debug connection timeout"))?;
        let mut last_err = None;

        let stream = loop {
            if should_abort() {
                bail!(
                    "aborted connecting to Starlark debug server at {addr_str}: target process exited"
                );
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!(
                    "timed out connecting to Starlark debug server at {addr_str}: {}",
                    last_err.map_or_else(
                        || "deadline exceeded".to_string(),
                        |e: io::Error| e.to_string()
                    )
                ));
            }
            let resolved = (host, port).to_socket_addrs();
            match resolved {
                Ok(addrs) => {
                    let mut connected = None;
                    for addr in addrs {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if should_abort() || remaining.is_zero() {
                            break;
                        }
                        match TcpStream::connect_timeout(
                            &addr,
                            remaining.min(Duration::from_millis(250)),
                        ) {
                            Ok(stream) => {
                                connected = Some(stream);
                                break;
                            }
                            Err(err) => last_err = Some(err),
                        }
                    }
                    if let Some(stream) = connected {
                        break stream;
                    }
                }
                Err(err) => last_err = Some(err),
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
        };

        let _ = stream.set_nodelay(true);
        Self::from_stream(stream)
    }

    pub fn from_stream(
        stream: TcpStream,
    ) -> anyhow::Result<(Self, mpsc::Receiver<DebugServerEvent>)> {
        let mut reader = stream.try_clone()?;
        let pending: Arc<Mutex<HashMap<i64, mpsc::Sender<DebugEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = mpsc::channel();

        let pending_bg = Arc::clone(&pending);
        let closed_bg = Arc::clone(&closed);
        thread::Builder::new()
            .name("pesto-bazel-debug-reader".to_string())
            .spawn(move || {
                let disconnect_reason = loop {
                    match read_delimited_message::<DebugEvent>(&mut reader) {
                        Ok(Some(event)) => {
                            if event.sequence_number != 0 {
                                let sender =
                                    pending_bg.lock().unwrap().remove(&event.sequence_number);
                                if let Some(sender) = sender {
                                    let _ = sender.send(event);
                                }
                            } else if event_tx.send(DebugServerEvent::Event(event)).is_err() {
                                break None;
                            }
                        }
                        Ok(None) => break None,
                        Err(err) => {
                            if closed_bg.load(Ordering::SeqCst) {
                                break None;
                            }
                            break Some(err.to_string());
                        }
                    }
                };
                closed_bg.store(true, Ordering::SeqCst);
                pending_bg.lock().unwrap().clear();
                let _ = event_tx.send(DebugServerEvent::Disconnected(disconnect_reason));
            })?;

        Ok((
            Self {
                shutdown: stream.try_clone()?,
                writer: Mutex::new(stream),
                next_seq: AtomicI64::new(1),
                pending,
                closed,
            },
            event_rx,
        ))
    }

    pub fn send_request(
        &self,
        payload: debug_request::Payload,
    ) -> anyhow::Result<debug_event::Payload> {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            // Register under the same lock used when closing the connection.
            // A disconnect cannot slip between checking closed and inserting.
            let mut pending = self.pending.lock().unwrap();
            if self.closed.load(Ordering::SeqCst) {
                bail!("Starlark debug connection is closed");
            }
            pending.insert(seq, tx);
        }

        let request = DebugRequest {
            sequence_number: seq,
            payload: Some(payload),
        };
        let write_res = {
            let mut writer = self.writer.lock().unwrap();
            write_delimited_message(&mut *writer, &request)
        };
        if let Err(err) = write_res {
            self.pending.lock().unwrap().remove(&seq);
            return Err(err.into());
        }

        let event = match rx.recv_timeout(DEFAULT_REQUEST_TIMEOUT) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&seq);
                bail!("timed out waiting for debug server response to request {seq}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("debug server disconnected before responding to request {seq}");
            }
        };

        match event.payload {
            Some(debug_event::Payload::Error(err)) => bail!("{}", err.message),
            Some(payload) => Ok(payload),
            None => bail!("empty response payload from debug server"),
        }
    }

    pub fn set_breakpoints(&self, breakpoints: Vec<Breakpoint>) -> anyhow::Result<()> {
        let response = self.send_request(debug_request::Payload::SetBreakpoints(
            SetBreakpointsRequest {
                breakpoint: breakpoints,
            },
        ))?;
        if !matches!(response, debug_event::Payload::SetBreakpoints(_)) {
            bail!("unexpected response to SetBreakpoints");
        }
        Ok(())
    }

    pub fn start_debugging(&self) -> anyhow::Result<()> {
        let response = self.send_request(debug_request::Payload::StartDebugging(
            StartDebuggingRequest {},
        ))?;
        if !matches!(response, debug_event::Payload::StartDebugging(_)) {
            bail!("unexpected response to StartDebugging");
        }
        Ok(())
    }

    pub fn continue_execution(&self, thread_id: i64, stepping: Stepping) -> anyhow::Result<()> {
        let response = self.send_request(debug_request::Payload::ContinueExecution(
            ContinueExecutionRequest {
                thread_id,
                stepping: stepping as i32,
            },
        ))?;
        if !matches!(response, debug_event::Payload::ContinueExecution(_)) {
            bail!("unexpected response to ContinueExecution");
        }
        Ok(())
    }

    pub fn pause_thread(&self, thread_id: i64) -> anyhow::Result<()> {
        let response =
            self.send_request(debug_request::Payload::PauseThread(PauseThreadRequest {
                thread_id,
            }))?;
        if !matches!(response, debug_event::Payload::PauseThread(_)) {
            bail!("unexpected response to PauseThread");
        }
        Ok(())
    }

    pub fn list_frames(&self, thread_id: i64) -> anyhow::Result<Vec<Frame>> {
        match self.send_request(debug_request::Payload::ListFrames(ListFramesRequest {
            thread_id,
        }))? {
            debug_event::Payload::ListFrames(resp) => Ok(resp.frame),
            other => bail!("unexpected response to list_frames: {other:?}"),
        }
    }

    pub fn get_children(&self, thread_id: i64, value_id: i64) -> anyhow::Result<Vec<Value>> {
        match self.send_request(debug_request::Payload::GetChildren(GetChildrenRequest {
            thread_id,
            value_id,
        }))? {
            debug_event::Payload::GetChildren(resp) => Ok(resp.children),
            other => bail!("unexpected response to get_children: {other:?}"),
        }
    }

    pub fn evaluate(&self, thread_id: i64, statement: String) -> anyhow::Result<Value> {
        match self.send_request(debug_request::Payload::Evaluate(EvaluateRequest {
            thread_id,
            statement,
        }))? {
            debug_event::Payload::Evaluate(resp) => resp
                .result
                .ok_or_else(|| anyhow!("Bazel returned no evaluation result")),
            other => bail!("unexpected response to evaluate: {other:?}"),
        }
    }

    /// Called by the DAP input reader. Wake a blocked call without acquiring
    /// the writer lock. Leave an idle socket available for a best-effort detach.
    pub fn interrupt(&self) {
        let mut pending = self.pending.lock().unwrap();
        self.closed.store(true, Ordering::SeqCst);
        if !pending.is_empty() {
            pending.clear();
            let _ = self.shutdown.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Release a configured or paused server without waiting for another RPC
    /// response from a peer that may already be shutting down.
    pub fn detach(&self, configuring: bool) {
        self.interrupt();
        if let Ok(mut writer) = self.writer.try_lock() {
            let _ = writer.set_write_timeout(Some(Duration::from_millis(100)));
            let mut send = |payload| {
                let request = DebugRequest {
                    sequence_number: self.next_seq.fetch_add(1, Ordering::SeqCst),
                    payload: Some(payload),
                };
                let _ = write_delimited_message(&mut *writer, &request);
            };
            if configuring {
                send(debug_request::Payload::StartDebugging(
                    StartDebuggingRequest {},
                ));
            }
            send(debug_request::Payload::ContinueExecution(
                ContinueExecutionRequest::default(),
            ));
        }
        self.close();
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        let _ = self.shutdown.shutdown(std::net::Shutdown::Both);
    }
}

impl Drop for StarlarkDebugClient {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::net::TcpListener;

    use super::*;
    use crate::starlark_debugging::EvaluateResponse;
    use crate::starlark_debugging::Location;
    use crate::starlark_debugging::PauseReason;
    use crate::starlark_debugging::PausedThread;
    use crate::starlark_debugging::StartDebuggingResponse;
    use crate::starlark_debugging::ThreadPausedEvent;

    #[test]
    fn delimited_roundtrip_and_eof() {
        let mut buf = Vec::new();
        let req = DebugRequest {
            sequence_number: 42,
            payload: Some(debug_request::Payload::Evaluate(EvaluateRequest {
                thread_id: 7,
                statement: "x + 1".to_string(),
            })),
        };
        write_delimited_message(&mut buf, &req).unwrap();
        let mut cursor = Cursor::new(buf);
        let decoded: DebugRequest = read_delimited_message(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, req);
        assert!(
            read_delimited_message::<DebugRequest>(&mut cursor)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn client_request_response_and_async_event() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let req: DebugRequest = read_delimited_message(&mut sock).unwrap().unwrap();
            assert_eq!(req.sequence_number, 1);
            assert!(matches!(
                req.payload,
                Some(debug_request::Payload::StartDebugging(_))
            ));
            write_delimited_message(
                &mut sock,
                &DebugEvent {
                    sequence_number: req.sequence_number,
                    payload: Some(debug_event::Payload::StartDebugging(
                        StartDebuggingResponse {},
                    )),
                },
            )
            .unwrap();

            // Emit async thread paused event.
            write_delimited_message(
                &mut sock,
                &DebugEvent {
                    sequence_number: 0,
                    payload: Some(debug_event::Payload::ThreadPaused(ThreadPausedEvent {
                        thread: Some(PausedThread {
                            id: 9,
                            name: "main".to_string(),
                            pause_reason: PauseReason::HitBreakpoint as i32,
                            location: Some(Location {
                                path: "/ws/test.bzl".to_string(),
                                line_number: 10,
                                column_number: 1,
                            }),
                            conditional_breakpoint_error: None,
                        }),
                    })),
                },
            )
            .unwrap();

            // Respond to evaluate request.
            let req: DebugRequest = read_delimited_message(&mut sock).unwrap().unwrap();
            write_delimited_message(
                &mut sock,
                &DebugEvent {
                    sequence_number: req.sequence_number,
                    payload: Some(debug_event::Payload::Evaluate(EvaluateResponse {
                        result: Some(Value {
                            label: "eval".to_string(),
                            description: "123".to_string(),
                            r#type: "int".to_string(),
                            has_children: false,
                            id: 0,
                        }),
                    })),
                },
            )
            .unwrap();
        });

        let (client, events) = StarlarkDebugClient::connect_with_retry(
            "127.0.0.1",
            port,
            Duration::from_secs(5),
            || false,
        )
        .unwrap();
        client.start_debugging().unwrap();
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            DebugServerEvent::Event(ev) => match ev.payload {
                Some(debug_event::Payload::ThreadPaused(tp)) => {
                    assert_eq!(tp.thread.unwrap().id, 9);
                }
                other => panic!("unexpected event: {other:?}"),
            },
            DebugServerEvent::Disconnected(reason) => panic!("unexpected disconnect: {reason:?}"),
        }
        let val = client.evaluate(9, "120 + 3".to_string()).unwrap();
        assert_eq!(val.description, "123");
        assert_eq!(val.r#type, "int");
        client.close();
        server.join().unwrap();
    }
}
