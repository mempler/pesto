use std::collections::HashMap;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::net::TcpListener;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::bail;
use crossbeam_channel::unbounded;
use crossbeam_channel::Sender;
use log::debug;
use serde_json::json;
use serde_json::Value;
use starpls_bazel::debug_client::DebugServerEvent;
use starpls_bazel::debug_client::StarlarkDebugClient;
use starpls_bazel::starlark_debugging::breakpoint;
use starpls_bazel::starlark_debugging::debug_event;
use starpls_bazel::starlark_debugging::Breakpoint;
use starpls_bazel::starlark_debugging::Frame;
use starpls_bazel::starlark_debugging::Location;
use starpls_bazel::starlark_debugging::PauseReason;
use starpls_bazel::starlark_debugging::Stepping;
use starpls_bazel::starlark_debugging::Value as StarlarkValue;

use crate::dap::protocol;
use crate::dap::protocol::AttachArgs;
use crate::dap::protocol::LaunchArgs;

struct DapSender {
    writer: Mutex<Box<dyn Write + Send>>,
    next_seq: AtomicI64,
}

impl DapSender {
    fn new(writer: impl Write + Send + 'static) -> Self {
        Self {
            writer: Mutex::new(Box::new(writer)),
            next_seq: AtomicI64::new(1),
        }
    }

    fn send_raw(&self, msg: &Value) {
        if let Ok(mut writer) = self.writer.lock() {
            let _ = protocol::write_dap_message(&mut *writer, msg);
        }
    }

    fn send_response(&self, request_seq: i64, command: &str, body: Value) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        self.send_raw(&protocol::response_ok(seq, request_seq, command, body));
    }

    fn send_error(&self, request_seq: i64, command: &str, message: &str) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        self.send_raw(&protocol::response_err(seq, request_seq, command, message));
    }

    fn send_event(&self, name: &str, body: Value) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        self.send_raw(&protocol::event(seq, name, body));
    }

    fn send_output(&self, category: &str, output: &str) {
        self.send_event(
            "output",
            json!({
                "category": category,
                "output": output,
            }),
        );
    }
}

enum SessionEvent {
    DapMessage(Option<Value>),
    BazelEvent(DebugServerEvent),
    BazelExited(Option<i32>),
}

struct PausedThreadInfo {
    id: i64,
    name: String,
}

enum VarRef {
    Scope {
        thread_id: i64,
        bindings: Vec<StarlarkValue>,
    },
    Value {
        thread_id: i64,
        value_id: i64,
    },
}

struct DapSession {
    default_bazel_path: String,
    sender: Arc<DapSender>,
    event_tx: Sender<SessionEvent>,
    debug_client: Option<Arc<StarlarkDebugClient>>,
    bazel_child: Option<Arc<Mutex<Option<Child>>>>,
    bazel_exited: Arc<AtomicBool>,
    breakpoints_by_path: HashMap<String, Vec<Breakpoint>>,
    paused_threads: HashMap<i64, PausedThreadInfo>,
    next_handle_id: i64,
    frames: HashMap<i64, (i64, Frame)>,
    var_refs: HashMap<i64, (i64, VarRef)>,
    terminated: bool,
    should_exit: bool,
}

impl DapSession {
    fn new(
        default_bazel_path: String,
        sender: Arc<DapSender>,
        event_tx: Sender<SessionEvent>,
    ) -> Self {
        Self {
            default_bazel_path,
            sender,
            event_tx,
            debug_client: None,
            bazel_child: None,
            bazel_exited: Arc::new(AtomicBool::new(false)),
            breakpoints_by_path: HashMap::new(),
            paused_threads: HashMap::new(),
            next_handle_id: 1,
            frames: HashMap::new(),
            var_refs: HashMap::new(),
            terminated: false,
            should_exit: false,
        }
    }

    fn alloc_id(&mut self) -> i64 {
        let id = self.next_handle_id;
        self.next_handle_id += 1;
        id
    }

    fn clear_thread_handles(&mut self, thread_id: i64) {
        self.frames.retain(|_, (tid, _)| *tid != thread_id);
        self.var_refs.retain(|_, (tid, _)| *tid != thread_id);
    }

    fn emit_terminated(&mut self) {
        if !self.terminated {
            self.terminated = true;
            self.sender.send_event("terminated", json!({}));
        }
    }

    fn handle_event(&mut self, ev: SessionEvent) {
        match ev {
            SessionEvent::DapMessage(Some(msg)) => self.handle_dap_message(msg),
            SessionEvent::DapMessage(None) => {
                self.shutdown_target(true);
                self.should_exit = true;
            }
            SessionEvent::BazelEvent(DebugServerEvent::Event(event)) => {
                self.handle_bazel_event(event.payload);
            }
            SessionEvent::BazelEvent(DebugServerEvent::Disconnected(reason)) => {
                if let Some(reason) = reason {
                    debug!("Bazel debug server disconnected: {reason}");
                }
                self.emit_terminated();
            }
            SessionEvent::BazelExited(code) => {
                self.bazel_exited.store(true, Ordering::SeqCst);
                self.sender
                    .send_event("exited", json!({ "exitCode": code.unwrap_or(0) }));
                self.emit_terminated();
            }
        }
    }

    fn handle_bazel_event(&mut self, payload: Option<debug_event::Payload>) {
        match payload {
            Some(debug_event::Payload::ThreadPaused(tp)) => {
                let Some(thread) = tp.thread else {
                    return;
                };
                self.clear_thread_handles(thread.id);
                let name = if thread.name.is_empty() {
                    format!("Thread {}", thread.id)
                } else {
                    thread.name.clone()
                };
                self.paused_threads.insert(
                    thread.id,
                    PausedThreadInfo {
                        id: thread.id,
                        name,
                    },
                );

                let reason = match PauseReason::try_from(thread.pause_reason).ok() {
                    Some(PauseReason::HitBreakpoint) => "breakpoint",
                    Some(PauseReason::Stepping) => "step",
                    Some(PauseReason::ConditionalBreakpointError) => "exception",
                    Some(PauseReason::PauseThreadRequest | PauseReason::AllThreadsPaused) => {
                        "pause"
                    }
                    _ => "pause",
                };

                let mut body = json!({
                    "reason": reason,
                    "threadId": thread.id,
                    "allThreadsStopped": false,
                });
                if let Some(err) = thread.conditional_breakpoint_error {
                    if !err.message.is_empty() {
                        body["text"] = Value::String(err.message);
                    }
                }
                self.sender.send_event("stopped", body);
            }
            Some(debug_event::Payload::ThreadContinued(tc)) => {
                self.paused_threads.remove(&tc.thread_id);
                self.clear_thread_handles(tc.thread_id);
                self.sender.send_event(
                    "continued",
                    json!({
                        "threadId": tc.thread_id,
                        "allThreadsContinued": false,
                    }),
                );
            }
            _ => {}
        }
    }

    fn handle_dap_message(&mut self, msg: Value) {
        if msg.get("type").and_then(|t| t.as_str()) != Some("request") {
            return;
        }
        let seq = msg.get("seq").and_then(|v| v.as_i64()).unwrap_or(0);
        let command = msg
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let args = msg.get("arguments").cloned().unwrap_or_else(|| json!({}));

        let res = match command {
            "initialize" => Ok(json!({
                "supportsConfigurationDoneRequest": true,
                "supportsConditionalBreakpoints": true,
                "supportsEvaluateForHovers": true,
                "supportsTerminateRequest": true,
                "supportsSingleThreadExecutionRequests": true,
            })),
            "launch" => self.handle_launch(args),
            "attach" => self.handle_attach(args),
            "setBreakpoints" => self.handle_set_breakpoints(&args),
            "setExceptionBreakpoints" => Ok(json!({ "breakpoints": [] })),
            "configurationDone" => self.handle_configuration_done(),
            "threads" => Ok(self.handle_threads()),
            "stackTrace" => self.handle_stack_trace(&args),
            "scopes" => self.handle_scopes(&args),
            "variables" => self.handle_variables(&args),
            "evaluate" => self.handle_evaluate(&args),
            "continue" => self.handle_continue(&args, Stepping::None),
            "next" => self.handle_continue(&args, Stepping::Over),
            "stepIn" => self.handle_continue(&args, Stepping::Into),
            "stepOut" => self.handle_continue(&args, Stepping::Out),
            "pause" => self.handle_pause(&args),
            "terminate" => {
                self.shutdown_target(true);
                self.should_exit = true;
                Ok(json!({}))
            }
            "disconnect" => {
                let terminate = args
                    .get("terminateDebuggee")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                self.shutdown_target(terminate);
                self.should_exit = true;
                Ok(json!({}))
            }
            other => Err(anyhow!("unsupported DAP command: {other}")),
        };

        match res {
            Ok(body) => {
                self.sender.send_response(seq, command, body);
                if matches!(command, "launch" | "attach") {
                    self.sender.send_event("initialized", json!({}));
                }
            }
            Err(err) => {
                self.sender.send_error(seq, command, &err.to_string());
            }
        }
    }

    fn flush_breakpoints(&self) -> anyhow::Result<()> {
        let Some(client) = &self.debug_client else {
            return Ok(());
        };
        let all: Vec<Breakpoint> = self
            .breakpoints_by_path
            .values()
            .flat_map(|bps| bps.iter().cloned())
            .collect();
        client.set_breakpoints(all)
    }

    fn bridge_debug_events(&self, rx: std::sync::mpsc::Receiver<DebugServerEvent>) {
        let tx = self.event_tx.clone();
        thread::Builder::new()
            .name("starpls-dap-bazel-events".to_string())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    let is_disconnect = matches!(ev, DebugServerEvent::Disconnected(_));
                    if tx.send(SessionEvent::BazelEvent(ev)).is_err() || is_disconnect {
                        break;
                    }
                }
            })
            .ok();
    }

    fn handle_launch(&mut self, raw_args: Value) -> anyhow::Result<Value> {
        let args: LaunchArgs = serde_json::from_value(raw_args)?;
        let mut targets = args.targets;
        if let Some(t) = args.target {
            if !t.is_empty() && !targets.contains(&t) {
                targets.push(t);
            }
        }
        if targets.is_empty() {
            bail!("launch configuration requires at least one target in `targets` or `target`");
        }

        let port = match args.port {
            Some(p) if p != 0 => p,
            _ => {
                let listener = TcpListener::bind((args.host.as_str(), 0))?;
                listener.local_addr()?.port()
            }
        };

        let bazel_bin = args
            .bazel_path
            .as_deref()
            .unwrap_or(&self.default_bazel_path);
        let mut cmd = Command::new(bazel_bin);
        if let Some(cwd) = &args.cwd {
            if !cwd.is_empty() {
                cmd.current_dir(cwd);
            }
        }
        cmd.args(&args.startup_args);
        cmd.arg(&args.bazel_command);
        cmd.arg("--experimental_skylark_debug");
        if args.host != "127.0.0.1" && args.host != "localhost" {
            cmd.arg(format!(
                "--experimental_skylark_debug_server_address={}",
                args.host
            ));
        }
        cmd.arg(format!("--experimental_skylark_debug_server_port={port}"));
        if args.reset_analysis {
            cmd.arg("--experimental_skylark_debug_reset_analysis");
        }
        if args.verbose_logging {
            cmd.arg("--experimental_skylark_debug_verbose_logging");
        }
        if args.nobuild {
            cmd.arg("--nobuild");
        }
        cmd.args(&args.bazel_args);
        cmd.args(&targets);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        self.sender.send_output(
            "console",
            &format!(
                "Launching {bazel_bin} {} (Starlark debug server on {}:{port})\n",
                targets.join(" "),
                args.host
            ),
        );

        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        if let Some(stdout) = stdout {
            let sender = Arc::clone(&self.sender);
            thread::Builder::new()
                .name("starpls-dap-bazel-stdout".to_string())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        sender.send_output("stdout", &line);
                        line.clear();
                    }
                })
                .ok();
        }
        if let Some(stderr) = stderr {
            let sender = Arc::clone(&self.sender);
            thread::Builder::new()
                .name("starpls-dap-bazel-stderr".to_string())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        sender.send_output("stderr", &line);
                        line.clear();
                    }
                })
                .ok();
        }

        self.bazel_exited.store(false, Ordering::SeqCst);
        let child_arc = Arc::new(Mutex::new(Some(child)));
        self.bazel_child = Some(Arc::clone(&child_arc));

        let exited_flag = Arc::clone(&self.bazel_exited);
        let tx = self.event_tx.clone();
        thread::Builder::new()
            .name("starpls-dap-bazel-wait".to_string())
            .spawn(move || loop {
                let poll = {
                    let mut guard = child_arc.lock().unwrap();
                    let Some(child) = guard.as_mut() else {
                        return;
                    };
                    child.try_wait()
                };
                match poll {
                    Ok(Some(status)) => {
                        exited_flag.store(true, Ordering::SeqCst);
                        let _ = tx.send(SessionEvent::BazelExited(status.code()));
                        return;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(50)),
                    Err(_) => {
                        exited_flag.store(true, Ordering::SeqCst);
                        let _ = tx.send(SessionEvent::BazelExited(None));
                        return;
                    }
                }
            })
            .ok();

        let exited_check = Arc::clone(&self.bazel_exited);
        let (client, event_rx) = StarlarkDebugClient::connect_with_retry(
            &args.host,
            port,
            Duration::from_millis(args.connect_timeout_ms),
            move || exited_check.load(Ordering::SeqCst),
        )?;
        self.debug_client = Some(Arc::new(client));
        self.bridge_debug_events(event_rx);
        if !self.breakpoints_by_path.is_empty() {
            self.flush_breakpoints()?;
        }

        Ok(json!({}))
    }

    fn handle_attach(&mut self, raw_args: Value) -> anyhow::Result<Value> {
        let args: AttachArgs = serde_json::from_value(raw_args)?;
        let (client, event_rx) = StarlarkDebugClient::connect_with_retry(
            &args.host,
            args.port,
            Duration::from_millis(args.connect_timeout_ms),
            || false,
        )?;
        self.debug_client = Some(Arc::new(client));
        self.bridge_debug_events(event_rx);
        if !self.breakpoints_by_path.is_empty() {
            self.flush_breakpoints()?;
        }
        Ok(json!({}))
    }

    fn handle_set_breakpoints(&mut self, args: &Value) -> anyhow::Result<Value> {
        let source = args.get("source").cloned().unwrap_or_else(|| json!({}));
        let raw_path = source
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let path = raw_path.strip_prefix("file://").unwrap_or(raw_path);
        let requested = args
            .get("breakpoints")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut paths = vec![path.to_string()];
        if let Ok(canon) = fs::canonicalize(path) {
            if let Some(canon_str) = canon.to_str() {
                if canon_str != path {
                    paths.push(canon_str.to_string());
                }
            }
        }

        let mut bazel_bps = Vec::new();
        let mut dap_bps = Vec::new();

        for bp in requested {
            let line = bp.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let expression = bp
                .get("condition")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            for p in &paths {
                bazel_bps.push(Breakpoint {
                    condition: Some(breakpoint::Condition::Location(Location {
                        path: p.clone(),
                        line_number: line,
                        column_number: 0,
                    })),
                    expression: expression.clone(),
                });
            }
            let bp_id = self.alloc_id();
            dap_bps.push(json!({
                "id": bp_id,
                "verified": true,
                "line": line,
                "source": source,
            }));
        }

        self.breakpoints_by_path.insert(path.to_string(), bazel_bps);
        self.flush_breakpoints()?;

        Ok(json!({ "breakpoints": dap_bps }))
    }

    fn handle_configuration_done(&self) -> anyhow::Result<Value> {
        if let Some(client) = &self.debug_client {
            client.start_debugging()?;
        }
        Ok(json!({}))
    }

    fn handle_threads(&self) -> Value {
        let mut threads: Vec<_> = self.paused_threads.values().collect();
        threads.sort_by_key(|t| t.id);
        let list: Vec<Value> = threads
            .into_iter()
            .map(|t| json!({ "id": t.id, "name": t.name }))
            .collect();
        json!({ "threads": list })
    }

    fn handle_stack_trace(&mut self, args: &Value) -> anyhow::Result<Value> {
        let thread_id = args
            .get("threadId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("missing threadId"))?;
        let start_frame = args.get("startFrame").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let levels = args
            .get("levels")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        let client = self
            .debug_client
            .as_ref()
            .ok_or_else(|| anyhow!("not connected to Bazel debug server"))?
            .clone();
        let frames = client.list_frames(thread_id)?;
        let total = frames.len();
        self.clear_thread_handles(thread_id);

        let mut dap_frames = Vec::new();
        for frame in frames {
            let frame_id = self.alloc_id();
            let mut obj = json!({
                "id": frame_id,
                "name": if frame.function_name.is_empty() {
                    "<toplevel>"
                } else {
                    frame.function_name.as_str()
                },
                "line": 0,
                "column": 0,
            });
            if let Some(loc) = &frame.location {
                obj["line"] = json!(loc.line_number);
                obj["column"] = json!(loc.column_number);
                if !loc.path.is_empty() {
                    let file_name = std::path::Path::new(&loc.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&loc.path);
                    obj["source"] = json!({
                        "name": file_name,
                        "path": loc.path,
                    });
                }
            }
            self.frames.insert(frame_id, (thread_id, frame));
            dap_frames.push(obj);
        }

        let sliced: Vec<Value> = dap_frames
            .into_iter()
            .skip(start_frame)
            .take(levels.unwrap_or(usize::MAX))
            .collect();

        Ok(json!({
            "stackFrames": sliced,
            "totalFrames": total,
        }))
    }

    fn handle_scopes(&mut self, args: &Value) -> anyhow::Result<Value> {
        let frame_id = args
            .get("frameId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("missing frameId"))?;
        let (thread_id, scopes) = self
            .frames
            .get(&frame_id)
            .map(|(tid, f)| (*tid, f.scope.clone()))
            .ok_or_else(|| anyhow!("unknown frameId: {frame_id}"))?;

        let mut dap_scopes = Vec::new();
        for scope in scopes {
            let var_ref = self.alloc_id();
            self.var_refs.insert(
                var_ref,
                (
                    thread_id,
                    VarRef::Scope {
                        thread_id,
                        bindings: scope.binding,
                    },
                ),
            );
            dap_scopes.push(json!({
                "name": scope.name,
                "variablesReference": var_ref,
                "expensive": false,
            }));
        }

        Ok(json!({ "scopes": dap_scopes }))
    }

    fn handle_variables(&mut self, args: &Value) -> anyhow::Result<Value> {
        let var_ref_id = args
            .get("variablesReference")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("missing variablesReference"))?;

        let (thread_id, values) = match self.var_refs.get(&var_ref_id) {
            Some((
                _,
                VarRef::Scope {
                    thread_id,
                    bindings,
                },
            )) => (*thread_id, bindings.clone()),
            Some((
                _,
                VarRef::Value {
                    thread_id,
                    value_id,
                },
            )) => {
                let tid = *thread_id;
                let vid = *value_id;
                let client = self
                    .debug_client
                    .as_ref()
                    .ok_or_else(|| anyhow!("not connected to Bazel debug server"))?;
                (tid, client.get_children(tid, vid)?)
            }
            None => bail!("unknown variablesReference: {var_ref_id}"),
        };

        let mut dap_vars = Vec::new();
        for v in values {
            let child_ref = if v.has_children && v.id != 0 {
                let id = self.alloc_id();
                self.var_refs.insert(
                    id,
                    (
                        thread_id,
                        VarRef::Value {
                            thread_id,
                            value_id: v.id,
                        },
                    ),
                );
                id
            } else {
                0
            };
            let mut obj = json!({
                "name": v.label,
                "value": v.description,
                "variablesReference": child_ref,
            });
            if !v.r#type.is_empty() {
                obj["type"] = Value::String(v.r#type);
            }
            dap_vars.push(obj);
        }

        Ok(json!({ "variables": dap_vars }))
    }

    fn handle_evaluate(&mut self, args: &Value) -> anyhow::Result<Value> {
        let expression = args
            .get("expression")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing expression"))?
            .to_string();
        let thread_id = args
            .get("frameId")
            .and_then(|v| v.as_i64())
            .and_then(|fid| self.frames.get(&fid).map(|(tid, _)| *tid))
            .or_else(|| self.paused_threads.keys().next().copied())
            .ok_or_else(|| anyhow!("no paused thread available for evaluation"))?;
        let client = self
            .debug_client
            .as_ref()
            .ok_or_else(|| anyhow!("not connected to Bazel debug server"))?;
        let result = client.evaluate(thread_id, expression)?;
        let var_ref = if result.has_children && result.id != 0 {
            let id = self.alloc_id();
            self.var_refs.insert(
                id,
                (
                    thread_id,
                    VarRef::Value {
                        thread_id,
                        value_id: result.id,
                    },
                ),
            );
            id
        } else {
            0
        };
        let mut obj = json!({
            "result": result.description,
            "variablesReference": var_ref,
        });
        if !result.r#type.is_empty() {
            obj["type"] = Value::String(result.r#type);
        }
        Ok(obj)
    }

    fn handle_continue(&mut self, args: &Value, stepping: Stepping) -> anyhow::Result<Value> {
        let thread_id = args.get("threadId").and_then(|v| v.as_i64()).unwrap_or(0);
        let client = self
            .debug_client
            .as_ref()
            .ok_or_else(|| anyhow!("not connected to Bazel debug server"))?;
        client.continue_execution(thread_id, stepping)?;
        if thread_id == 0 {
            self.paused_threads.clear();
            self.frames.clear();
            self.var_refs.clear();
            Ok(json!({ "allThreadsContinued": true }))
        } else {
            Ok(json!({ "allThreadsContinued": false }))
        }
    }

    fn handle_pause(&self, args: &Value) -> anyhow::Result<Value> {
        let thread_id = args.get("threadId").and_then(|v| v.as_i64()).unwrap_or(0);
        let client = self
            .debug_client
            .as_ref()
            .ok_or_else(|| anyhow!("not connected to Bazel debug server"))?;
        if client.pause_thread(thread_id).is_err() && thread_id != 0 {
            client.pause_thread(0)?;
        }
        Ok(json!({}))
    }

    fn shutdown_target(&mut self, terminate_debuggee: bool) {
        if let Some(client) = self.debug_client.take() {
            let _ = client.continue_execution(0, Stepping::None);
            client.close();
        }
        if terminate_debuggee {
            if let Some(child_arc) = self.bazel_child.take() {
                if let Some(mut child) = child_arc.lock().unwrap().take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

pub(crate) fn run(
    mut reader: impl BufRead + Send + 'static,
    writer: impl Write + Send + 'static,
    default_bazel_path: String,
) -> anyhow::Result<()> {
    let (event_tx, event_rx) = unbounded::<SessionEvent>();
    let sender = Arc::new(DapSender::new(writer));

    let dap_tx = event_tx.clone();
    thread::Builder::new()
        .name("starpls-dap-stdin".to_string())
        .spawn(move || loop {
            match protocol::read_dap_message(&mut reader) {
                Ok(Some(msg)) => {
                    if dap_tx.send(SessionEvent::DapMessage(Some(msg))).is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => {
                    let _ = dap_tx.send(SessionEvent::DapMessage(None));
                    break;
                }
            }
        })?;

    let mut session = DapSession::new(default_bazel_path, sender, event_tx);
    while let Ok(ev) = event_rx.recv() {
        session.handle_event(ev);
        if session.should_exit {
            break;
        }
    }
    Ok(())
}
