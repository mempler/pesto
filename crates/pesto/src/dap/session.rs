//! One event loop owns the target, DAP writer, breakpoint set and stop state.
//! Only the transport interrupt is shared with the input reader.
use std::io::BufRead;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use crossbeam_channel::Sender;
use crossbeam_channel::bounded;
use pesto_bazel::debug_client::DebugServerEvent;
use pesto_bazel::debug_client::StarlarkDebugClient;
use pesto_bazel::starlark_debugging::PauseReason;
use pesto_bazel::starlark_debugging::Stepping;
use pesto_bazel::starlark_debugging::debug_event;
use serde_json::Value;
use serde_json::json;

use self::inspection::Inspection;
use self::launch::Launched;
use self::sources::Sources;
use super::protocol;
use super::protocol::AttachArgs;
use super::protocol::LaunchArgs;

mod inspection;
mod launch;
mod sources;

type Connection = (StarlarkDebugClient, mpsc::Receiver<DebugServerEvent>);

enum SessionEvent {
    Input(Option<Value>),
    Connected(u64, Result<Connection>),
    Bazel(u64, DebugServerEvent),
    Output(u64, &'static str, String),
    PipeClosed(u64),
}

#[derive(Default)]
struct Interrupt {
    closing: AtomicBool,
    client: Mutex<Weak<StarlarkDebugClient>>,
}

impl Interrupt {
    fn stop(&self) {
        self.closing.store(true, Ordering::Release);
        if let Some(client) = self.client.lock().unwrap().upgrade() {
            client.interrupt();
        }
    }
}

struct Pending {
    seq: i64,
    command: String,
    cancelled: Arc<AtomicBool>,
}

enum Phase {
    Waiting,
    Ready,
    Connecting(Pending),
    Configuring,
    Running,
    Paused,
    Closing(Instant),
    Ended,
}

#[derive(Clone)]
enum Target {
    Launch(Value),
    Attach(Value),
}

struct DapSession {
    default_bazel_path: String,
    events: Sender<SessionEvent>,
    interrupt: Arc<Interrupt>,
    writer: Box<dyn Write>,
    sequence: i64,
    write_error: Option<std::io::Error>,
    phase: Phase,
    // Messages from a retired child or reader cannot change a new session.
    epoch: u64,
    target: Option<Target>,
    debug_client: Option<Arc<StarlarkDebugClient>>,
    child: Option<Launched>,
    inspection: Inspection,
    sources: Sources,
}

impl DapSession {
    fn send(&mut self, message: &Value) {
        self.sequence += 1;
        if self.write_error.is_none() {
            self.write_error = protocol::write_dap_message(&mut self.writer, message).err();
        }
    }

    fn event(&mut self, event: &str, body: Value) {
        self.send(&protocol::event(self.sequence, event, body));
    }

    fn respond(&mut self, seq: i64, command: &str, result: Result<Value>) {
        let response = match result {
            Ok(body) => protocol::response_ok(self.sequence, seq, command, body),
            Err(error) => protocol::response_err(self.sequence, seq, command, &error.to_string()),
        };
        self.send(&response);
    }

    fn shutdown(&mut self, terminate: bool, reason: &str) {
        self.epoch += 1;
        let old = std::mem::replace(&mut self.phase, Phase::Ended);
        if let Some(client) = self.debug_client.take() {
            client.detach(matches!(old, Phase::Configuring));
        }
        self.inspection.clear();
        if let Some(child) = self.child.take() {
            if terminate {
                drop(child);
            } else {
                child.detach();
            }
        }
        if let Phase::Connecting(pending) = old {
            pending.cancelled.store(true, Ordering::Release);
            self.respond(
                pending.seq,
                &pending.command,
                Err(anyhow::anyhow!("{reason}")),
            );
        }
    }

    fn poll_child(&mut self) {
        let Some(child) = &mut self.child else { return };
        let code = match child.poll() {
            Ok(Some(status)) => status.code().unwrap_or(-1),
            Ok(None) => {
                let Phase::Closing(since) = self.phase else {
                    return;
                };
                if since.elapsed() < Duration::from_secs(2) {
                    return;
                }
                -1
            }
            Err(_) => -1,
        };
        self.shutdown(
            true,
            &format!("Bazel exited before debugger connection (code {code})"),
        );
        self.event("exited", json!({"exitCode": code}));
        self.event("terminated", json!({}));
    }

    fn start(&mut self, seq: i64, command: &str, args: Value) -> Result<()> {
        let target = match command {
            "restart" => {
                let previous = self
                    .target
                    .clone()
                    .context("no previous launch or attach")?;
                let replacement = args.get("arguments").filter(|arg| !arg.is_null()).cloned();
                self.shutdown(true, "target restarted");
                match previous {
                    Target::Launch(old) => Target::Launch(replacement.unwrap_or(old)),
                    Target::Attach(old) => Target::Attach(replacement.unwrap_or(old)),
                }
            }
            "launch" => Target::Launch(args),
            _ => Target::Attach(args),
        };
        ensure!(
            matches!(self.phase, Phase::Ready | Phase::Ended),
            "a debug session is already active"
        );
        ensure!(
            !self.interrupt.closing.load(Ordering::Acquire),
            "debug session closing"
        );
        self.epoch += 1;
        let epoch = self.epoch;
        let (host, port, timeout) = match &target {
            Target::Launch(value) => {
                let mut launch: LaunchArgs = serde_json::from_value(value.clone())?;
                self.sources.configure(
                    launch.cwd.as_deref().map(Into::into),
                    std::mem::take(&mut launch.path_mappings),
                )?;
                let host = launch.host.clone();
                let timeout = launch.connect_timeout_ms;
                let (child, port) =
                    Launched::spawn(launch, &self.default_bazel_path, epoch, &self.events)?;
                self.child = Some(child);
                self.event("output",json!({"category":"console","output":format!("Launching Bazel with Starlark debugger on {host}:{port}\n")}));
                (host, port, timeout)
            }
            Target::Attach(value) => {
                let attach: AttachArgs = serde_json::from_value(value.clone())?;
                self.sources.configure(None, attach.path_mappings)?;
                ensure!(attach.port != 0, "attach requires a nonzero port");
                (attach.host, attach.port, attach.connect_timeout_ms)
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let abort = Arc::clone(&cancelled);
        let events = self.events.clone();
        let task = thread::Builder::new()
            .name("pesto-dap-connect".into())
            .spawn(move || {
                let result = StarlarkDebugClient::connect_with_retry(
                    &host,
                    port,
                    Duration::from_millis(timeout),
                    || abort.load(Ordering::Acquire),
                );
                let _ = events.send(SessionEvent::Connected(epoch, result));
            });
        if let Err(error) = task {
            self.child.take();
            return Err(error.into());
        }
        self.target = Some(target);
        self.phase = Phase::Connecting(Pending {
            seq,
            command: command.to_owned(),
            cancelled,
        });
        Ok(())
    }

    fn connected(&mut self, connection: Result<Connection>) {
        let (client, rx) = match connection {
            Ok(pair) => pair,
            Err(error) => {
                self.shutdown(true, &error.to_string());
                return;
            }
        };
        let client = Arc::new(client);
        *self.interrupt.client.lock().unwrap() = Arc::downgrade(&client);
        self.debug_client = Some(client);
        if self.interrupt.closing.load(Ordering::Acquire) {
            self.shutdown(true, "debug session closing");
            return;
        }
        let epoch = self.epoch;
        let events = self.events.clone();
        let bridge = thread::Builder::new()
            .name("pesto-dap-events".into())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    if events.send(SessionEvent::Bazel(epoch, event)).is_err() {
                        break;
                    }
                }
            });
        if let Err(error) = bridge {
            self.shutdown(true, &error.to_string());
            return;
        }
        let Phase::Connecting(start) = std::mem::replace(&mut self.phase, Phase::Configuring)
        else {
            unreachable!()
        };
        self.respond(start.seq, &start.command, Ok(json!({})));
        self.event("initialized", json!({}));
    }

    fn execution_phase(&mut self) {
        self.phase = if self.inspection.is_empty() {
            Phase::Running
        } else {
            Phase::Paused
        };
    }

    fn bazel(&mut self, event: DebugServerEvent) {
        let event = match event {
            DebugServerEvent::Event(event) => event,
            DebugServerEvent::Disconnected(reason) => {
                self.debug_client.take();
                self.inspection.clear();
                if let Some(reason) = reason {
                    self.event("output",json!({"category":"stderr","output":format!("Bazel debug connection closed: {reason}\n")}));
                }
                if self.child.is_some() {
                    // Bazel can close the debug socket just before exiting.
                    self.phase = Phase::Closing(Instant::now());
                } else {
                    self.shutdown(false, "debug server disconnected");
                    self.event("terminated", json!({}));
                }
                return;
            }
        };
        match event.payload {
            Some(debug_event::Payload::ThreadPaused(tp)) => {
                let Some(thread) = tp.thread else { return };
                // Bazel can suspend workers while waiting for StartDebugging.
                // This internal pause has no inspectable editor stop.
                if thread.pause_reason == PauseReason::Initializing as i32 {
                    return;
                }
                let name = if thread.name.is_empty() {
                    format!("Thread {}", thread.id)
                } else {
                    thread.name
                };
                self.inspection.paused(thread.id, name);
                if !matches!(self.phase, Phase::Configuring) {
                    self.execution_phase();
                }
                let reason = match PauseReason::try_from(thread.pause_reason).ok() {
                    Some(PauseReason::HitBreakpoint) => "breakpoint",
                    Some(PauseReason::Stepping) => "step",
                    Some(PauseReason::ConditionalBreakpointError) => "exception",
                    _ => "pause",
                };
                let mut body =
                    json!({"reason":reason,"threadId":thread.id,"allThreadsStopped":false});
                if reason == "breakpoint"
                    && let Some(location) = thread.location
                    && let Some((id, changed)) = self.sources.hit(&location)
                {
                    body["hitBreakpointIds"] = json!([id]);
                    if let Some(bp) = changed {
                        self.event("breakpoint", bp);
                    }
                }
                if let Some(err) = thread.conditional_breakpoint_error
                    && !err.message.is_empty()
                {
                    body["text"] = Value::String(err.message);
                }
                self.event("stopped", body);
            }
            Some(debug_event::Payload::ThreadContinued(tc)) => {
                self.inspection.continued(tc.thread_id);
                if !matches!(self.phase, Phase::Configuring) {
                    self.execution_phase();
                }
                self.event(
                    "continued",
                    json!({"threadId":tc.thread_id,"allThreadsContinued":tc.thread_id==0}),
                );
            }
            _ => {}
        }
    }

    fn request(&mut self, command: &str, args: &Value) -> Result<Value> {
        match command {
            "initialize" => {
                ensure!(
                    matches!(self.phase, Phase::Waiting),
                    "session already initialized"
                );
                self.sources.initialize(args);
                self.phase = Phase::Ready;
                Ok(json!({
                    "supportsConfigurationDoneRequest":true,
                    "supportsConditionalBreakpoints":true,
                    "supportsEvaluateForHovers":true,
                    "supportsTerminateRequest":true,
                    "supportTerminateDebuggee":true,
                    "supportsRestartRequest":true,
                    "supportsDelayedStackTraceLoading":true,
                    "supportsSingleThreadExecutionRequests":true,
                }))
            }
            "setBreakpoints" => self.sources.set(
                self.debug_client.as_deref().context("no debug target")?,
                args,
            ),
            "setExceptionBreakpoints" => Ok(json!({"breakpoints":[]})),
            "configurationDone" => {
                ensure!(
                    matches!(self.phase, Phase::Configuring),
                    "no target awaiting configuration"
                );
                self.debug_client
                    .as_ref()
                    .context("no debug target")?
                    .start_debugging()?;
                self.execution_phase();
                Ok(json!({}))
            }
            "threads" => Ok(self.handle_threads()),
            "stackTrace" => self.handle_stack_trace(args),
            "scopes" => self.handle_scopes(args),
            "variables" => self.handle_variables(args),
            "evaluate" => self.handle_evaluate(args),
            "continue" | "next" | "stepIn" | "stepOut" => {
                ensure!(matches!(self.phase, Phase::Paused), "no paused thread");
                let mode = match command {
                    "next" => Stepping::Over,
                    "stepIn" => Stepping::Into,
                    "stepOut" => Stepping::Out,
                    _ => Stepping::None,
                };
                let result = self.handle_continue(args, mode);
                self.execution_phase();
                result
            }
            "pause" => self.handle_pause(args),
            other => bail!("unsupported DAP command: {other}"),
        }
    }

    fn input(&mut self, msg: &Value) -> bool {
        if msg["type"] != "request" {
            return true;
        }
        let seq = msg["seq"].as_i64().unwrap_or_default();
        let command = msg["command"].as_str().unwrap_or_default();
        let args = msg.get("arguments").cloned().unwrap_or_else(|| json!({}));
        match command {
            "disconnect" | "terminate" => {
                let terminate =
                    command == "terminate" || args["terminateDebuggee"].as_bool().unwrap_or(true);
                self.shutdown(terminate, "debug session closing");
                self.respond(seq, command, Ok(json!({})));
                if command == "terminate" {
                    self.event("terminated", json!({}));
                }
                return false;
            }
            "launch" | "attach" | "restart" => {
                if let Err(error) = self.start(seq, command, args) {
                    self.respond(seq, command, Err(error));
                }
            }
            _ => {
                let result = self.request(command, &args);
                self.respond(seq, command, result);
            }
        }
        true
    }
}

pub(crate) fn run(
    mut reader: impl BufRead + Send + 'static,
    writer: impl Write + Send + 'static,
    default_bazel_path: String,
) -> Result<()> {
    let (events, rx) = bounded(256);
    let interrupt = Arc::new(Interrupt::default());
    let control = Arc::clone(&interrupt);
    let input = events.clone();
    thread::Builder::new()
        .name("pesto-dap-stdin".into())
        .spawn(move || {
            loop {
                let message = protocol::read_dap_message(&mut reader).unwrap_or_default();
                let closing = message.as_ref().is_none_or(|m| {
                    m["type"] == "request"
                        && matches!(m["command"].as_str(), Some("terminate" | "disconnect"))
                });
                if closing {
                    control.stop();
                }
                if input.send(SessionEvent::Input(message)).is_err() || closing {
                    break;
                }
            }
        })?;
    let mut session = DapSession {
        default_bazel_path,
        events,
        interrupt,
        writer: Box::new(writer),
        sequence: 1,
        write_error: None,
        phase: Phase::Waiting,
        epoch: 0,
        target: None,
        debug_client: None,
        child: None,
        inspection: Inspection::default(),
        sources: Sources::default(),
    };
    loop {
        let event = if session.child.is_some() {
            rx.recv_timeout(Duration::from_millis(40)).ok()
        } else {
            Some(rx.recv()?)
        };
        match event {
            Some(SessionEvent::Input(None)) => {
                session.shutdown(true, "editor disconnected");
                break;
            }
            Some(SessionEvent::Input(Some(msg))) => {
                if !session.input(&msg) {
                    break;
                }
            }
            Some(SessionEvent::Connected(epoch, result)) if epoch == session.epoch => {
                session.connected(result);
            }
            Some(SessionEvent::Bazel(epoch, event)) if epoch == session.epoch => {
                session.bazel(event);
            }
            Some(SessionEvent::PipeClosed(epoch)) if epoch == session.epoch => {
                if let Some(child) = &mut session.child {
                    child.pipe_closed();
                }
            }
            Some(SessionEvent::Output(epoch, category, output)) if epoch == session.epoch => {
                session.event("output", json!({"category":category,"output":output}));
            }
            _ => {}
        }
        session.poll_child();
        if let Some(err) = session.write_error.take() {
            session.shutdown(true, "editor output closed");
            return Err(err.into());
        }
    }
    Ok(())
}
