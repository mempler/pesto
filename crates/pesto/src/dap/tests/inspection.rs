//! Exercise the real protocol bridge across two independently suspended threads.
use std::net::TcpStream;
use std::sync::mpsc;
use std::thread;

use pesto_bazel::debug_client::read_delimited_message;
use pesto_bazel::debug_client::write_delimited_message;
use pesto_bazel::starlark_debugging::DebugEvent;
use pesto_bazel::starlark_debugging::DebugRequest;
use pesto_bazel::starlark_debugging::Error;
use pesto_bazel::starlark_debugging::EvaluateResponse;
use pesto_bazel::starlark_debugging::Frame;
use pesto_bazel::starlark_debugging::GetChildrenResponse;
use pesto_bazel::starlark_debugging::ListFramesResponse;
use pesto_bazel::starlark_debugging::PausedThread;
use pesto_bazel::starlark_debugging::Scope;
use pesto_bazel::starlark_debugging::Stepping;
use pesto_bazel::starlark_debugging::ThreadContinuedEvent;
use pesto_bazel::starlark_debugging::ThreadPausedEvent;
use pesto_bazel::starlark_debugging::Value as StarlarkValue;
use pesto_bazel::starlark_debugging::debug_event::Payload as Reply;
use pesto_bazel::starlark_debugging::debug_request::Payload as Request;
use serde_json::Value;
use serde_json::json;

use crate::dap::test_support::Editor;
use crate::dap::test_support::event;

fn list() -> StarlarkValue {
    // Deliberately reuse a Bazel value ID on both threads.
    StarlarkValue {
        id: 11,
        label: "items".into(),
        r#type: "list".into(),
        has_children: true,
        ..Default::default()
    }
}

// Bazel 9 can expose locals through ListFrames while Evaluate reports them
// as undefined. Include shadowing and malformed labels to constrain fallback.
fn frame_with_locals() -> Frame {
    let binding = |name: &str| StarlarkValue {
        label: name.to_owned(),
        description: format!("value of {name}"),
        ..Default::default()
    };
    Frame {
        function_name: "_impl".into(),
        scope: vec![
            Scope {
                name: "local".into(),
                binding: vec![
                    binding("name"),
                    StarlarkValue {
                        label: "ctx".into(),
                        r#type: "ctx".into(),
                        description: "<rule context>".into(),
                        ..list()
                    },
                    binding("shadowed"),
                    binding("other_error"),
                    binding("ctx.label"),
                ],
            },
            Scope {
                name: "global".into(),
                binding: vec![binding("shadowed"), binding("global_only")],
            },
        ],
        ..Default::default()
    }
}

fn reply(request: &Request) -> Reply {
    match request {
        Request::SetBreakpoints(_) => Reply::SetBreakpoints(Default::default()),
        Request::StartDebugging(_) => Reply::StartDebugging(Default::default()),
        Request::ListFrames(req) if req.thread_id == 9 => Reply::ListFrames(ListFramesResponse {
            frame: vec![frame_with_locals()],
        }),
        Request::Evaluate(req) if req.thread_id == 9 => Reply::Error(Error {
            message: match req.statement.as_str() {
                "other_error" => "name 'other_error' is not defined: more detail".into(),
                "str(ctx.label)" => "name 'ctx' is not defined".into(),
                name => format!("name '{name}' is not defined"),
            },
        }),
        Request::ListFrames(_) => Reply::ListFrames(ListFramesResponse {
            frame: ["top", "caller"]
                .map(|name| Frame {
                    function_name: name.into(),
                    scope: vec![Scope {
                        name: "local".into(),
                        binding: vec![
                            list(),
                            StarlarkValue {
                                label: "flag".into(),
                                ..Default::default()
                            },
                        ],
                    }],
                    ..Default::default()
                })
                .into(),
        }),
        Request::GetChildren(req) => {
            assert_eq!(req.value_id, 11);
            Reply::GetChildren(GetChildrenResponse {
                children: (0..3)
                    .map(|i| StarlarkValue {
                        label: format!("[{i}]"),
                        description: format!("{}-{i}", req.thread_id),
                        ..Default::default()
                    })
                    .collect(),
            })
        }
        Request::Evaluate(req) if req.statement == "missing" => {
            Reply::Evaluate(EvaluateResponse { result: None })
        }
        Request::Evaluate(req) => Reply::Evaluate(EvaluateResponse {
            result: Some(StarlarkValue {
                description: req.thread_id.to_string(),
                ..list()
            }),
        }),
        // Do not emit a ThreadContinued notification. Handles must already
        // be invalid by the time the editor sees the successful response.
        Request::ContinueExecution(_) => Reply::ContinueExecution(Default::default()),
        Request::PauseThread(req) if req.thread_id == 42 => Reply::Error(Error {
            message: "no such thread".into(),
        }),
        Request::PauseThread(_) => Reply::PauseThread(Default::default()),
    }
}

struct Suspended {
    dap: Editor,
    bazel: TcpStream,
    requests: mpsc::Receiver<Request>,
}

impl Suspended {
    fn request(&mut self, command: &str, args: Value, success: bool) -> Value {
        self.dap.send(command, args);
        let response = self.dap.response();
        assert_eq!(response["success"], success, "{response}");
        response
    }

    fn ok(&mut self, command: &str, args: Value) -> Value {
        self.request(command, args, true)["body"].take()
    }

    fn reject(&mut self, command: &str, args: Value) {
        self.request(command, args, false);
    }

    fn event(&mut self, payload: Reply, expected: &str) {
        event(&mut self.bazel, 0, payload);
        assert_eq!(self.dap.next()["event"], expected);
    }

    fn paused(&mut self, id: i64) {
        self.event(
            Reply::ThreadPaused(ThreadPausedEvent {
                thread: Some(PausedThread {
                    id,
                    ..Default::default()
                }),
            }),
            "stopped",
        );
    }

    fn top(&mut self, thread_id: i64) -> i64 {
        self.ok("stackTrace", json!({"threadId":thread_id,"levels":1}))["stackFrames"][0]["id"]
            .as_i64()
            .unwrap()
    }

    fn scope(&mut self, frame_id: i64) -> i64 {
        self.ok("scopes", json!({"frameId":frame_id}))["scopes"][0]["variablesReference"]
            .as_i64()
            .unwrap()
    }

    fn items(&mut self, scope: i64) -> i64 {
        self.ok("variables", json!({"variablesReference":scope}))["variables"][0]["variablesReference"].as_i64().unwrap()
    }

    fn resumes(&self) -> Vec<(i64, Stepping)> {
        self.requests
            .try_iter()
            .filter_map(|req| match req {
                Request::ContinueExecution(req) => Some((req.thread_id, req.stepping())),
                _ => None,
            })
            .collect()
    }
}

fn with_paused_threads(test: impl FnOnce(&mut Suspended)) {
    let mut dap = Editor::new(json!({}));
    let mut socket = dap.attach(json!({}));
    socket.set_nodelay(true).unwrap();
    let (tx, requests) = mpsc::channel();
    let mut editor = Suspended {
        dap,
        bazel: socket.try_clone().unwrap(),
        requests,
    };
    let bazel = thread::spawn(move || {
        while let Ok(Some(message)) = read_delimited_message::<DebugRequest>(&mut socket) {
            let req = message.payload.unwrap();
            let payload = Some(reply(&req));
            if tx.send(req).is_err() {
                break;
            }
            if write_delimited_message(
                &mut socket,
                &DebugEvent {
                    sequence_number: message.sequence_number,
                    payload,
                },
            )
            .is_err()
            {
                break;
            }
        }
    });
    editor.ok("configurationDone", json!({}));
    editor.paused(7);
    editor.paused(8);
    test(&mut editor);
    editor.dap.disconnect();
    bazel.join().unwrap();
}

#[test]
fn zero_levels_returns_all_remaining_frames() {
    with_paused_threads(|editor| {
        let all = editor.ok("stackTrace", json!({"threadId":7,"levels":0}));
        assert_eq!(all["totalFrames"], 2);
        assert_eq!(all["stackFrames"].as_array().unwrap().len(), 2);
        let rest = editor.ok(
            "stackTrace",
            json!({"threadId":7,"startFrame":1,"levels":0}),
        );
        assert_eq!(rest["stackFrames"], json!([all["stackFrames"][1]]));
        editor.reject("stackTrace", json!({"threadId":7, "startFrame":-1}));
    });
}

#[test]
fn later_stack_pages_preserve_earlier_handles_until_resume() {
    with_paused_threads(|editor| {
        let top = editor.top(7);
        let scope = editor.scope(top);
        let items = editor.items(scope);
        let other_top = editor.top(8);
        let other_scope = editor.scope(other_top);
        let other_items = editor.items(other_scope);
        let rest = editor.ok(
            "stackTrace",
            json!({"threadId":7,"startFrame":1,"levels":1}),
        );
        assert_eq!(rest["stackFrames"][0]["name"], "caller");
        assert_eq!(editor.items(scope), items);
        assert_eq!(editor.top(7), top);
        assert_eq!(editor.scope(top), scope);
        for (reference, expected) in [(items, "7-0"), (other_items, "8-0")] {
            let children = editor.ok("variables", json!({"variablesReference":reference}));
            assert_eq!(children["variables"][0]["value"], expected);
        }
        assert_eq!(
            editor
                .requests
                .try_iter()
                .filter(|r| matches!(r, Request::ListFrames(_)))
                .count(),
            2
        );
    });
}

#[test]
fn variable_pages_select_bindings_and_children() {
    with_paused_threads(|editor| {
        let frame = editor.top(7);
        let scope = editor.scope(frame);
        let items = editor.items(scope);
        let binding = editor.ok(
            "variables",
            json!({"variablesReference":scope,"start":1,"count":0}),
        );
        assert_eq!(binding["variables"][0]["name"], "flag");
        let page = editor.ok(
            "variables",
            json!({"variablesReference":items,"start":1,"count":1}),
        );
        assert_eq!(page["variables"].as_array().unwrap().len(), 1);
        assert_eq!(page["variables"][0]["value"], "7-1");
        editor.reject("variables", json!({"variablesReference":items,"count":-1}));
    });
}

#[test]
fn evaluate_requires_a_current_top_frame() {
    with_paused_threads(|editor| {
        let frames = editor.ok("stackTrace", json!({"threadId":8}));
        let top = &frames["stackFrames"][0]["id"];
        let caller = &frames["stackFrames"][1]["id"];
        editor.reject("evaluate", json!({"expression":"items","frameId":caller}));
        editor.reject("evaluate", json!({"expression":"items","frameId":98765}));
        editor.reject("evaluate", json!({"expression":"items"}));
        let result = editor.ok("evaluate", json!({"expression":"items","frameId":top}));
        assert_eq!(result["result"], "8");
        let children = editor.ok(
            "variables",
            json!({"variablesReference":result["variablesReference"]}),
        );
        assert_eq!(children["variables"][0]["value"], "8-0");
        editor.event(
            Reply::ThreadContinued(ThreadContinuedEvent { thread_id: 8 }),
            "continued",
        );
        editor.paused(8);
        editor.reject("evaluate", json!({"expression":"items","frameId":top}));
        editor.reject(
            "variables",
            json!({"variablesReference":result["variablesReference"]}),
        );
        assert_eq!(
            editor
                .requests
                .try_iter()
                .filter(|r| matches!(r, Request::Evaluate(_)))
                .count(),
            1
        );
    });
}

#[test]
fn continue_defaults_to_every_thread() {
    with_paused_threads(|editor| {
        let frame = editor.top(8);
        let body = editor.ok("continue", json!({"threadId":7}));
        assert_eq!(body["allThreadsContinued"], true);
        assert_eq!(editor.resumes(), [(0, Stepping::None)]);
        assert_eq!(editor.ok("threads", json!({}))["threads"], json!([]));
        editor.reject("scopes", json!({"frameId":frame}));
        editor.reject("stackTrace", json!({"threadId":7}));
    });
}

#[test]
fn single_thread_step_expires_only_that_pause_generation() {
    with_paused_threads(|editor| {
        let top = editor.top(7);
        let scope = editor.scope(top);
        let items = editor.items(scope);
        let other = editor.top(8);
        editor.ok("stepIn", json!({"threadId":7,"singleThread":true}));
        assert_eq!(editor.resumes(), [(7, Stepping::Into)]);
        editor.reject("scopes", json!({"frameId":top}));
        editor.reject("variables", json!({"variablesReference":scope}));
        editor.reject("variables", json!({"variablesReference":items}));
        editor.reject("stackTrace", json!({"threadId":7}));
        editor.paused(7);
        assert_ne!(editor.top(7), top);
        editor.reject("evaluate", json!({"frameId":top,"expression":"items"}));
        let result = editor.ok("continue", json!({"threadId":8,"singleThread":true}));
        assert_eq!(result["allThreadsContinued"], false);
        editor.reject("scopes", json!({"frameId":other}));
        assert_eq!(editor.resumes(), [(8, Stepping::None)]);
    });
}

#[test]
fn default_step_resumes_peers_without_stepping_them() {
    with_paused_threads(|editor| {
        editor.ok("stepOut", json!({"threadId":8}));
        let mut calls = editor.resumes();
        calls.sort_by_key(|(id, _)| *id);
        assert_eq!(calls, [(7, Stepping::None), (8, Stepping::Out)]);
        assert_eq!(editor.ok("threads", json!({}))["threads"], json!([]));
    });
}

#[test]
fn invalid_thread_requests_never_broaden_to_all_threads() {
    with_paused_threads(|editor| {
        editor.reject("pause", json!({"threadId":42}));
        editor.reject("next", json!({}));
        editor.reject("continue", json!({"threadId":7,"singleThread":"yes"}));
        editor.reject("stepOut", json!({"threadId":0}));
        let paused: Vec<_> = editor
            .requests
            .try_iter()
            .filter_map(|r| match r {
                Request::PauseThread(req) => Some(req.thread_id),
                Request::ContinueExecution(_) => panic!("unexpected resume"),
                _ => None,
            })
            .collect();
        assert_eq!(paused, [42]);
    });
}

#[test]
fn variable_filters_precede_paging_and_do_not_reissue_child_requests() {
    with_paused_threads(|editor| {
        let frame = editor.top(7);
        let scope = editor.scope(frame);
        let items = editor.items(scope);
        let indexed = editor.ok(
            "variables",
            json!({"variablesReference":scope,"filter":"indexed"}),
        );
        assert_eq!(indexed["variables"], json!([]));
        let named = editor.ok(
            "variables",
            json!({"variablesReference":items,"filter":"named"}),
        );
        assert_eq!(named["variables"], json!([]));
        for start in [0, 1, 3] {
            let result = editor.ok(
                "variables",
                json!({"variablesReference":items,"filter":"indexed","start":start,"count":1}),
            );
            let vars = result["variables"].as_array().unwrap();
            if start == 3 {
                assert!(vars.is_empty());
            } else {
                assert_eq!(vars[0]["name"], format!("[{start}]"));
            }
        }
        assert_eq!(
            editor
                .requests
                .try_iter()
                .filter(|r| matches!(r, Request::GetChildren(_)))
                .count(),
            1
        );
    });
}

#[test]
fn missing_evaluation_result_is_an_error_and_keeps_the_pause_valid() {
    with_paused_threads(|editor| {
        let frame = editor.top(7);
        editor.reject("evaluate", json!({"frameId":frame,"expression":"missing"}));
        let result = editor.ok("evaluate", json!({"frameId":frame,"expression":"items"}));
        assert_eq!(result["result"], "7");
    });
}

#[test]
fn bazel_undefined_name_is_resolved_only_for_an_unambiguous_bare_local() {
    with_paused_threads(|editor| {
        editor.paused(9);
        let frame = editor.top(9);
        for expression in [
            "shadowed",
            "global_only",
            "other_error",
            "ctx.label",
            "str(ctx.label)",
            "absent",
        ] {
            editor.reject("evaluate", json!({"frameId":frame,"expression":expression}));
        }
        let name = editor.ok("evaluate", json!({"frameId":frame,"expression":"name"}));
        assert_eq!(name["result"], "value of name");
        assert_eq!(name["variablesReference"], 0);
        let ctx = editor.ok("evaluate", json!({"frameId":frame,"expression":"ctx"}));
        assert_eq!(ctx["result"], "<rule context>");
        assert_eq!(ctx["type"], "ctx");
        let children = editor.ok(
            "variables",
            json!({"variablesReference":ctx["variablesReference"]}),
        );
        assert_eq!(children["variables"][0]["value"], "9-0");
    });
}
