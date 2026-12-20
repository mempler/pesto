use std::io::BufReader;
use std::net::TcpListener;
use std::net::TcpStream;
use std::thread;
use std::time::Duration;

use serde_json::json;
use serde_json::Value;
use starpls_bazel::debug_client::read_delimited_message;
use starpls_bazel::debug_client::write_delimited_message;
use starpls_bazel::starlark_debugging::debug_event;
use starpls_bazel::starlark_debugging::debug_request;
use starpls_bazel::starlark_debugging::ContinueExecutionResponse;
use starpls_bazel::starlark_debugging::DebugEvent;
use starpls_bazel::starlark_debugging::DebugRequest;
use starpls_bazel::starlark_debugging::EvaluateResponse;
use starpls_bazel::starlark_debugging::Frame;
use starpls_bazel::starlark_debugging::GetChildrenResponse;
use starpls_bazel::starlark_debugging::ListFramesResponse;
use starpls_bazel::starlark_debugging::Location;
use starpls_bazel::starlark_debugging::PauseReason;
use starpls_bazel::starlark_debugging::PauseThreadResponse;
use starpls_bazel::starlark_debugging::PausedThread;
use starpls_bazel::starlark_debugging::Scope;
use starpls_bazel::starlark_debugging::SetBreakpointsResponse;
use starpls_bazel::starlark_debugging::StartDebuggingResponse;
use starpls_bazel::starlark_debugging::Stepping;
use starpls_bazel::starlark_debugging::ThreadContinuedEvent;
use starpls_bazel::starlark_debugging::ThreadPausedEvent;
use starpls_bazel::starlark_debugging::Value as StarlarkValue;

use crate::dap::protocol::read_dap_message;
use crate::dap::protocol::write_dap_message;
use crate::dap::session;

fn recv_dap_until(
    reader: &mut BufReader<TcpStream>,
    mut pred: impl FnMut(&Value) -> bool,
) -> Value {
    loop {
        let msg = read_dap_message(reader)
            .unwrap()
            .expect("unexpected EOF waiting for DAP message");
        if pred(&msg) {
            return msg;
        }
    }
}

#[test]
fn dap_end_to_end_with_mock_bazel_debug_server() {
    // 1. Start mock Bazel Starlark debug server.
    let bazel_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bazel_port = bazel_listener.local_addr().unwrap().port();
    let mock_bazel = thread::spawn(move || {
        let (mut sock, _) = bazel_listener.accept().unwrap();
        let mut saw_bp = false;
        while let Some(req) = read_delimited_message::<DebugRequest>(&mut sock).unwrap() {
            let seq = req.sequence_number;
            match req.payload.unwrap() {
                debug_request::Payload::SetBreakpoints(bp_req) => {
                    assert!(!bp_req.breakpoint.is_empty());
                    assert_eq!(bp_req.breakpoint[0].expression, "x > 1");
                    saw_bp = true;
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::SetBreakpoints(
                                SetBreakpointsResponse {},
                            )),
                        },
                    )
                    .unwrap();
                }
                debug_request::Payload::StartDebugging(_) => {
                    assert!(saw_bp, "breakpoints should be flushed before start");
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::StartDebugging(
                                StartDebuggingResponse {},
                            )),
                        },
                    )
                    .unwrap();
                    // Immediately hit breakpoint on thread 7.
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: 0,
                            payload: Some(debug_event::Payload::ThreadPaused(ThreadPausedEvent {
                                thread: Some(PausedThread {
                                    id: 7,
                                    name: "rule_impl".to_string(),
                                    pause_reason: PauseReason::HitBreakpoint as i32,
                                    location: Some(Location {
                                        path: "/ws/defs.bzl".to_string(),
                                        line_number: 12,
                                        column_number: 5,
                                    }),
                                    conditional_breakpoint_error: None,
                                }),
                            })),
                        },
                    )
                    .unwrap();
                }
                debug_request::Payload::ListFrames(req) => {
                    assert_eq!(req.thread_id, 7);
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::ListFrames(ListFramesResponse {
                                frame: vec![Frame {
                                    function_name: "_impl".to_string(),
                                    location: Some(Location {
                                        path: "/ws/defs.bzl".to_string(),
                                        line_number: 12,
                                        column_number: 5,
                                    }),
                                    scope: vec![Scope {
                                        name: "local".to_string(),
                                        binding: vec![StarlarkValue {
                                            label: "items".to_string(),
                                            description: "[1, 2]".to_string(),
                                            r#type: "list".to_string(),
                                            has_children: true,
                                            id: 99,
                                        }],
                                    }],
                                }],
                            })),
                        },
                    )
                    .unwrap();
                }
                debug_request::Payload::GetChildren(req) => {
                    assert_eq!(req.thread_id, 7);
                    assert_eq!(req.value_id, 99);
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::GetChildren(GetChildrenResponse {
                                children: vec![StarlarkValue {
                                    label: "[0]".to_string(),
                                    description: "1".to_string(),
                                    r#type: "int".to_string(),
                                    has_children: false,
                                    id: 0,
                                }],
                            })),
                        },
                    )
                    .unwrap();
                }
                debug_request::Payload::Evaluate(req) => {
                    assert_eq!(req.thread_id, 7);
                    assert_eq!(req.statement, "len(items)");
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::Evaluate(EvaluateResponse {
                                result: Some(StarlarkValue {
                                    label: "eval".to_string(),
                                    description: "2".to_string(),
                                    r#type: "int".to_string(),
                                    has_children: false,
                                    id: 0,
                                }),
                            })),
                        },
                    )
                    .unwrap();
                }
                debug_request::Payload::ContinueExecution(req) => {
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::ContinueExecution(
                                ContinueExecutionResponse {},
                            )),
                        },
                    )
                    .unwrap();
                    if req.thread_id == 7 && req.stepping == Stepping::Over as i32 {
                        write_delimited_message(
                            &mut sock,
                            &DebugEvent {
                                sequence_number: 0,
                                payload: Some(debug_event::Payload::ThreadContinued(
                                    ThreadContinuedEvent { thread_id: 7 },
                                )),
                            },
                        )
                        .unwrap();
                    } else if req.thread_id == 0 {
                        break;
                    }
                }
                debug_request::Payload::PauseThread(_) => {
                    write_delimited_message(
                        &mut sock,
                        &DebugEvent {
                            sequence_number: seq,
                            payload: Some(debug_event::Payload::PauseThread(
                                PauseThreadResponse {},
                            )),
                        },
                    )
                    .unwrap();
                }
            }
        }
    });

    // 2. Start DAP session over loopback TCP.
    let dap_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dap_port = dap_listener.local_addr().unwrap().port();
    let dap_server = thread::spawn(move || {
        let (stream, _) = dap_listener.accept().unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        session::run(reader, stream, "bazel".to_string()).unwrap();
    });

    let mut client_w = TcpStream::connect(("127.0.0.1", dap_port)).unwrap();
    client_w
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut client_r = BufReader::new(client_w.try_clone().unwrap());

    // initialize
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 1, "type": "request", "command": "initialize", "arguments": {} }),
    )
    .unwrap();
    let init = recv_dap_until(&mut client_r, |m| m["command"] == "initialize");
    assert_eq!(init["success"], true);
    assert_eq!(init["body"]["supportsConditionalBreakpoints"], true);

    // attach
    write_dap_message(
        &mut client_w,
        &json!({
            "seq": 2,
            "type": "request",
            "command": "attach",
            "arguments": { "host": "127.0.0.1", "port": bazel_port }
        }),
    )
    .unwrap();
    let attach = recv_dap_until(&mut client_r, |m| m["command"] == "attach");
    assert_eq!(attach["success"], true);
    let _initialized = recv_dap_until(&mut client_r, |m| m["event"] == "initialized");

    // setBreakpoints
    write_dap_message(
        &mut client_w,
        &json!({
            "seq": 3,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {
                "source": { "path": "/ws/defs.bzl" },
                "breakpoints": [{ "line": 12, "condition": "x > 1" }]
            }
        }),
    )
    .unwrap();
    let bp_resp = recv_dap_until(&mut client_r, |m| m["command"] == "setBreakpoints");
    assert_eq!(bp_resp["body"]["breakpoints"][0]["verified"], true);

    // configurationDone -> expect stopped event
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 4, "type": "request", "command": "configurationDone" }),
    )
    .unwrap();
    let stopped = recv_dap_until(&mut client_r, |m| m["event"] == "stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint");
    assert_eq!(stopped["body"]["threadId"], 7);

    // threads
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 5, "type": "request", "command": "threads" }),
    )
    .unwrap();
    let threads = recv_dap_until(&mut client_r, |m| m["command"] == "threads");
    assert_eq!(threads["body"]["threads"][0]["name"], "rule_impl");

    // stackTrace
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 6, "type": "request", "command": "stackTrace", "arguments": { "threadId": 7 } }),
    )
    .unwrap();
    let st = recv_dap_until(&mut client_r, |m| m["command"] == "stackTrace");
    let frame_id = st["body"]["stackFrames"][0]["id"].as_i64().unwrap();
    assert_eq!(st["body"]["stackFrames"][0]["name"], "_impl");

    // scopes
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 7, "type": "request", "command": "scopes", "arguments": { "frameId": frame_id } }),
    )
    .unwrap();
    let scopes = recv_dap_until(&mut client_r, |m| m["command"] == "scopes");
    let scope_ref = scopes["body"]["scopes"][0]["variablesReference"]
        .as_i64()
        .unwrap();

    // variables (scope) -> items (has children)
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 8, "type": "request", "command": "variables", "arguments": { "variablesReference": scope_ref } }),
    )
    .unwrap();
    let vars = recv_dap_until(&mut client_r, |m| m["command"] == "variables");
    assert_eq!(vars["body"]["variables"][0]["name"], "items");
    let items_ref = vars["body"]["variables"][0]["variablesReference"]
        .as_i64()
        .unwrap();
    assert!(items_ref > 0);

    // variables (children)
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 9, "type": "request", "command": "variables", "arguments": { "variablesReference": items_ref } }),
    )
    .unwrap();
    let children = recv_dap_until(&mut client_r, |m| m["command"] == "variables");
    assert_eq!(children["body"]["variables"][0]["name"], "[0]");
    assert_eq!(children["body"]["variables"][0]["value"], "1");

    // evaluate
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 10, "type": "request", "command": "evaluate", "arguments": { "frameId": frame_id, "expression": "len(items)" } }),
    )
    .unwrap();
    let eval = recv_dap_until(&mut client_r, |m| m["command"] == "evaluate");
    assert_eq!(eval["body"]["result"], "2");
    assert_eq!(eval["body"]["type"], "int");

    // next -> continued
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 11, "type": "request", "command": "next", "arguments": { "threadId": 7 } }),
    )
    .unwrap();
    let cont = recv_dap_until(&mut client_r, |m| m["event"] == "continued");
    assert_eq!(cont["body"]["threadId"], 7);

    // pause
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 12, "type": "request", "command": "pause", "arguments": { "threadId": 7 } }),
    )
    .unwrap();
    let pause_resp = recv_dap_until(&mut client_r, |m| m["command"] == "pause");
    assert_eq!(pause_resp["success"], true);

    // disconnect
    write_dap_message(
        &mut client_w,
        &json!({ "seq": 13, "type": "request", "command": "disconnect" }),
    )
    .unwrap();
    let disc = recv_dap_until(&mut client_r, |m| m["command"] == "disconnect");
    assert_eq!(disc["success"], true);

    dap_server.join().unwrap();
    mock_bazel.join().unwrap();
}
