use std::net::TcpStream;

use pesto_bazel::starlark_debugging::Frame;
use pesto_bazel::starlark_debugging::ListFramesResponse;
use pesto_bazel::starlark_debugging::PauseReason;
use pesto_bazel::starlark_debugging::PausedThread;
use pesto_bazel::starlark_debugging::SetBreakpointsResponse;
use pesto_bazel::starlark_debugging::StartDebuggingResponse;
use pesto_bazel::starlark_debugging::ThreadPausedEvent;
use pesto_bazel::starlark_debugging::breakpoint;
use pesto_bazel::starlark_debugging::debug_event::Payload;
use pesto_bazel::starlark_debugging::debug_request;
use serde_json::json;

use super::test_support::Editor;
use super::test_support::event;
use super::test_support::listen;
use super::test_support::request;

// Keep an outbound socket bound for the whole test. Closing a listener to
// find a free port can accidentally connect to a parallel test's server.
fn unavailable_port() -> (u16, (TcpStream, TcpStream)) {
    let listener = listen();
    let outbound = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (inbound, _) = listener.accept().unwrap();
    (outbound.local_addr().unwrap().port(), (outbound, inbound))
}

#[test]
fn configuration_requires_an_active_target() {
    let mut editor = Editor::new(json!({}));
    editor.send("configurationDone", json!({}));
    assert_eq!(editor.response()["success"], false);
    editor.send(
        "setBreakpoints",
        json!({"source":{"path":"/ws/file.bzl"},"breakpoints":[{"line":5}]}),
    );
    let response = editor.response();
    assert!(
        response["success"] == false || response["body"]["breakpoints"][0]["verified"] == false
    );
    editor.disconnect();
}

#[test]
fn launch_rejects_unsupported_hosts_before_starting_bazel() {
    let mut editor = Editor::new(json!({}));
    // A fixed port skips address binding. An empty executable path would
    // give a different error if we tried to spawn it before validation.
    editor.send(
        "launch",
        json!({
            "target":"//:test","host":"192.0.2.1","port":7300,
            "bazelPath":""
        }),
    );
    let response = editor.next();
    assert_eq!(response["success"], false);
    let message = response["message"].as_str().unwrap();
    assert!(
        message.contains("127.0.0.1") && message.contains("attach"),
        "{message}"
    );

    let _peer = editor.attach(json!({"host":"127.0.0.1"}));
    editor.disconnect();
}

#[test]
fn disconnect_interrupts_a_connection_attempt() {
    let mut editor = Editor::new(json!({}));
    let (port, _sockets) = unavailable_port();
    editor.send("attach", json!({"port":port, "connectTimeoutMs":8000}));
    // The response must arrive inside the two second read deadline.
    editor.send("disconnect", json!({}));
    let interrupted = editor.next();
    assert_eq!(interrupted["command"], "attach");
    assert_eq!(interrupted["success"], false);
    assert_eq!(editor.response()["success"], true);
    editor.worker.join().unwrap();
}

#[test]
fn disconnect_interrupts_a_pending_bazel_call() {
    let mut editor = Editor::new(json!({}));
    let mut peer = editor.attach(json!({}));
    editor.send("configurationDone", json!({}));
    assert!(matches!(
        request(&mut peer).payload,
        Some(debug_request::Payload::StartDebugging(_))
    ));
    // Leave the protobuf request unanswered, including any shutdown request.
    editor.send("disconnect", json!({}));
    let interrupted = editor.next();
    assert_eq!(interrupted["command"], "configurationDone");
    assert_eq!(interrupted["success"], false);
    assert_eq!(editor.response()["success"], true);
    editor.worker.join().unwrap();
}

#[test]
fn socket_loss_retires_the_target_and_a_restart_ignores_old_events() {
    let mut editor = Editor::new(json!({}));
    let peer = editor.attach(json!({}));
    drop(peer);
    assert_eq!(editor.next()["event"], "terminated");
    editor.send("configurationDone", json!({}));
    assert_eq!(editor.response()["success"], false);
    let listener = listen();
    editor.send(
        "restart",
        json!({"arguments":{"port":listener.local_addr().unwrap().port()}}),
    );
    let restarted = editor.response();
    assert_eq!(restarted["success"], true, "{restarted}");
    assert_eq!(editor.next()["event"], "initialized");
    let (mut second, _) = listener.accept().unwrap();
    editor.send("configurationDone", json!({}));
    let start = request(&mut second);
    event(
        &mut second,
        start.sequence_number,
        Payload::StartDebugging(StartDebuggingResponse {}),
    );
    assert_eq!(editor.next()["success"], true);
    drop(second);
    assert_eq!(editor.next()["event"], "terminated");
    editor.disconnect();
}

#[test]
fn mapped_breakpoints_wait_for_a_real_hit_and_roundtrip_uri_coordinates() {
    let mut editor =
        Editor::new(json!({"pathFormat":"uri","linesStartAt1":false,"columnsStartAt1":false}));
    let local = std::env::temp_dir();
    let uri = url::Url::from_file_path(local.join("a b.bzl"))
        .unwrap()
        .to_string();
    let mut peer =
        editor.attach(json!({"pathMappings":[{"localRoot":local, "remoteRoot":"/remote"}]}));
    editor.send("setBreakpoints", json!({
        "source":{"path":uri},
        "breakpoints":[{"line":3,"condition":"x == 7"},{"line":-1},{"line":7,"hitCondition":"2"}]
    }));
    let set = request(&mut peer);
    let Some(debug_request::Payload::SetBreakpoints(bps)) = set.payload else {
        panic!()
    };
    assert_eq!(bps.breakpoint.len(), 1);
    let bp = &bps.breakpoint[0];
    assert_eq!(bp.expression, "x == 7");
    let Some(breakpoint::Condition::Location(mut location)) = bp.condition.clone() else {
        panic!()
    };
    assert_eq!(location.path, "/remote/a b.bzl");
    assert_eq!(location.line_number, 4);
    event(
        &mut peer,
        set.sequence_number,
        Payload::SetBreakpoints(SetBreakpointsResponse {}),
    );
    let response = editor.response();
    let results = response["body"]["breakpoints"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    for result in results {
        assert_eq!(result["verified"], false);
        assert!(result["message"].is_string());
    }
    editor.send("configurationDone", json!({}));
    let start = request(&mut peer);
    event(
        &mut peer,
        start.sequence_number,
        Payload::StartDebugging(StartDebuggingResponse {}),
    );
    assert_eq!(editor.response()["success"], true);
    location.column_number = 6;
    event(
        &mut peer,
        0,
        Payload::ThreadPaused(ThreadPausedEvent {
            thread: Some(PausedThread {
                id: 5,
                pause_reason: PauseReason::HitBreakpoint as i32,
                location: Some(location.clone()),
                ..Default::default()
            }),
        }),
    );
    let changed = editor.next();
    assert_eq!(changed["event"], "breakpoint");
    assert_eq!(changed["body"]["breakpoint"]["id"], results[0]["id"]);
    assert_eq!(changed["body"]["breakpoint"]["verified"], true);
    assert_eq!(editor.next()["event"], "stopped");
    editor.send("stackTrace", json!({"threadId":5,"levels":0}));
    let trace = request(&mut peer);
    event(
        &mut peer,
        trace.sequence_number,
        Payload::ListFrames(ListFramesResponse {
            frame: vec![Frame {
                location: Some(location),
                ..Default::default()
            }],
        }),
    );
    let frame = &editor.response()["body"]["stackFrames"][0];
    assert_eq!(frame["source"]["path"], uri);
    assert_eq!(frame["line"], 3);
    assert_eq!(frame["column"], 5);
    drop(peer);
    editor.disconnect();
}

#[cfg(unix)]
#[test]
fn failed_launch_reaps_the_owned_process_before_reply() {
    use std::fs;

    let mut editor = Editor::new(json!({}));
    let (port, _sockets) = unavailable_port();
    let pid_path = std::env::temp_dir().join(format!("pesto-dap-{}.pid", std::process::id()));
    editor.send(
        "launch",
        json!({
            "target":"//:test","bazelPath":"/bin/sh","connectTimeoutMs":450,"port":port,
            "startupArgs":["-c","echo $$ > \"$0\"; exec sleep 8", pid_path]
        }),
    );
    let result = editor.response();
    assert_eq!(result["success"], false);
    let pid = fs::read_to_string(&pid_path).unwrap();
    fs::remove_file(pid_path).unwrap();
    let alive = process_exists(&pid);
    editor.disconnect();
    assert!(
        !alive,
        "failed launch returned before reaping process {pid}"
    );
}

#[cfg(unix)]
fn process_exists(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .output()
        .unwrap()
        .status
        .success()
}

#[cfg(unix)]
fn launch_args(port: u16, label: &str) -> serde_json::Value {
    // The test owns the protobuf socket. Shell output and exit still have to
    // travel through the real launch worker and the session's writer.
    json!({
        "target":"//:test",
        "bazelPath":"/bin/sh",
        "startupArgs":["-c", r#"echo "$0 $$"; exec sleep 8"#, label],
        "port":port,
        "connectTimeoutMs":1000
    })
}

#[cfg(unix)]
#[test]
fn rejected_launch_keeps_the_attached_target_connected() {
    let mut editor = Editor::new(json!({}));
    let mut attached = editor.attach(json!({}));
    let second = listen();
    editor.send(
        "launch",
        launch_args(second.local_addr().unwrap().port(), "other"),
    );
    assert_eq!(editor.response()["success"], false);
    editor.send("configurationDone", json!({}));
    let start = request(&mut attached);
    assert!(matches!(
        start.payload,
        Some(debug_request::Payload::StartDebugging(_))
    ));
    event(
        &mut attached,
        start.sequence_number,
        Payload::StartDebugging(StartDebuggingResponse {}),
    );
    assert_eq!(editor.response()["success"], true);
    drop(attached);
    editor.disconnect();
}

#[cfg(unix)]
fn launched_target(editor: &mut Editor, label: &str, restart: bool) -> (TcpStream, String) {
    let listener = listen();
    let args = launch_args(listener.local_addr().unwrap().port(), label);
    if restart {
        editor.send("restart", json!({"arguments":args}));
    } else {
        editor.send("launch", args);
    }
    let mut initialized = false;
    let mut pid = None;
    while !initialized || pid.is_none() {
        let msg = editor.next();
        if msg["type"] == "response" {
            assert_eq!(msg["success"], true, "{msg}");
        } else if msg["event"] == "initialized" {
            initialized = true;
        } else if msg["event"] == "output" {
            if msg["body"]["category"] == "stdout" {
                let output = msg["body"]["output"].as_str().unwrap();
                let (tag, id) = output.trim().split_once(' ').unwrap();
                assert_eq!(tag, label, "stale output from an earlier launch");
                pid = Some(id.to_owned());
            }
        } else {
            panic!("unexpected event during launch: {msg}");
        }
    }

    let (mut socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    editor.send(
        "setBreakpoints",
        json!({
            "source":{"path":std::env::temp_dir().join("defs.bzl")},
            "breakpoints":[{"line":12,"condition":label}]
        }),
    );
    let set = request(&mut socket);
    let Some(debug_request::Payload::SetBreakpoints(bps)) = set.payload else {
        panic!()
    };
    assert_eq!(bps.breakpoint.len(), 1);
    assert_eq!(bps.breakpoint[0].expression, label);
    event(
        &mut socket,
        set.sequence_number,
        Payload::SetBreakpoints(SetBreakpointsResponse {}),
    );
    assert_eq!(editor.next()["success"], true);
    editor.send("configurationDone", json!({}));
    let start = request(&mut socket);
    assert!(matches!(
        start.payload,
        Some(debug_request::Payload::StartDebugging(_))
    ));
    event(
        &mut socket,
        start.sequence_number,
        Payload::StartDebugging(StartDebuggingResponse {}),
    );
    assert_eq!(editor.next()["success"], true);
    (socket, pid.unwrap())
}

#[cfg(unix)]
fn pause_and_inspect(editor: &mut Editor, socket: &mut TcpStream) -> i64 {
    event(
        socket,
        0,
        Payload::ThreadPaused(ThreadPausedEvent {
            thread: Some(PausedThread {
                id: 5,
                ..Default::default()
            }),
        }),
    );
    assert_eq!(editor.next()["event"], "stopped");
    editor.send("stackTrace", json!({"threadId":5}));
    let list = request(socket);
    assert!(matches!(
        list.payload,
        Some(debug_request::Payload::ListFrames(_))
    ));
    event(
        socket,
        list.sequence_number,
        Payload::ListFrames(ListFramesResponse {
            frame: vec![Frame::default()],
        }),
    );
    editor.next()["body"]["stackFrames"][0]["id"]
        .as_i64()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn restart_reaps_the_previous_launch_and_requests_fresh_configuration() {
    let mut editor = Editor::new(json!({}));
    let (mut first, old_pid) = launched_target(&mut editor, "old", false);
    let stale = pause_and_inspect(&mut editor, &mut first);

    let (mut second, new_pid) = launched_target(&mut editor, "new", true);
    drop(first);
    assert!(!process_exists(&old_pid));
    assert!(process_exists(&new_pid));
    editor.send("threads", json!({}));
    assert_eq!(editor.next()["body"]["threads"], json!([]));
    let current = pause_and_inspect(&mut editor, &mut second);
    assert_ne!(stale, current);
    editor.send("scopes", json!({"frameId":stale}));
    assert_eq!(editor.next()["success"], false);
    editor.send("scopes", json!({"frameId":current}));
    assert_eq!(editor.next()["success"], true);
    drop(second);
    editor.disconnect();
    assert!(!process_exists(&new_pid));
}

#[test]
fn initialize_is_accepted_only_once() {
    let mut editor = Editor::new(json!({}));
    editor.send("initialize", json!({"linesStartAt1":false}));
    assert_eq!(editor.response()["success"], false);
    editor.disconnect();
}

#[test]
fn bazel_initialization_pause_does_not_consume_configuration_done() {
    let mut editor = Editor::new(json!({}));
    let mut peer = editor.attach(json!({}));
    // Bazel may report a startup pause while the editor is still preparing
    // breakpoints. StartDebugging is the only way out of that pause.
    event(
        &mut peer,
        0,
        Payload::ThreadPaused(ThreadPausedEvent {
            thread: Some(PausedThread {
                id: 7,
                pause_reason: PauseReason::Initializing as i32,
                ..Default::default()
            }),
        }),
    );
    editor.send(
        "setBreakpoints",
        json!({
            "source":{"path":std::env::temp_dir().join("startup.bzl")},
            "breakpoints":[]
        }),
    );
    let set = request(&mut peer);
    event(
        &mut peer,
        set.sequence_number,
        Payload::SetBreakpoints(SetBreakpointsResponse {}),
    );
    assert_eq!(editor.response()["success"], true);
    editor.send("configurationDone", json!({}));
    let start = request(&mut peer);
    assert!(matches!(
        start.payload,
        Some(debug_request::Payload::StartDebugging(_))
    ));
    event(
        &mut peer,
        start.sequence_number,
        Payload::StartDebugging(StartDebuggingResponse {}),
    );
    assert_eq!(editor.response()["success"], true);
    editor.send("threads", json!({}));
    assert_eq!(editor.response()["body"]["threads"], json!([]));
    drop(peer);
    editor.disconnect();
}

#[cfg(unix)]
#[test]
fn failed_launch_drains_both_output_pipes_before_reporting_exit() {
    let (port, _sockets) = unavailable_port();
    let mut editor = Editor::new(json!({}));
    editor.send(
        "launch",
        json!({
            "target":"//:broken","bazelPath":"/bin/sh","port":port,
            "startupArgs":["-c","printf '%49152s' x; printf '%49152s' y >&2; exit 7"]
        }),
    );
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut failed = false;
    loop {
        let msg = editor.next();
        if msg["event"] == "exited" {
            assert_eq!(msg["body"]["exitCode"], 7);
            break;
        }
        if msg["type"] == "response" {
            assert_eq!(msg["success"], false);
            failed = true;
        } else if msg["event"] == "output" {
            let text = msg["body"]["output"].as_str().unwrap();
            match msg["body"]["category"].as_str().unwrap() {
                "stdout" => stdout.push_str(text),
                "stderr" => stderr.push_str(text),
                _ => {}
            }
        }
    }
    assert!(failed);
    assert_eq!(stdout.len(), 49152);
    assert_eq!(stderr.len(), 49152);
    assert!(stdout.ends_with('x') && stderr.ends_with('y'));
    assert_eq!(editor.next()["event"], "terminated");
    editor.disconnect();
}

#[cfg(unix)]
#[test]
fn disconnect_during_launch_reaps_the_connecting_child() {
    let mut editor = Editor::new(json!({}));
    let (port, _sockets) = unavailable_port();
    let mut args = launch_args(port, "connecting");
    args["connectTimeoutMs"] = json!(8000);
    editor.send("launch", args);
    let pid = loop {
        let msg = editor.next();
        if msg["body"]["category"] == "stdout" {
            break msg["body"]["output"]
                .as_str()
                .unwrap()
                .trim()
                .strip_prefix("connecting ")
                .unwrap()
                .to_owned();
        }
    };
    assert!(process_exists(&pid));
    editor.disconnect();
    assert!(!process_exists(&pid));
}
