//! Exercise the real transport and executables with controlled external tools.
#![cfg(unix)]

use std::fs;
use std::io::BufReader;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use lsp_server::Message;
use lsp_server::Notification;
use lsp_server::Request;
use serde_json::Value;
use serde_json::json;

const TIMEOUT: Duration = Duration::from_secs(5);

struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pesto-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("MODULE.bazel"), "module(name='sample')\n").unwrap();
        fs::write(root.join("BUILD.bazel"), "").unwrap();
        fs::write(root.join("sample.bzl"), "value = 1\nresult = value\n").unwrap();
        for tool in ["bazel", "curl"] {
            let path = root.join(tool);
            fs::write(&path, r#"#!/bin/sh
echo "$0 $*" >> calls
if test "$1" = "--batch" && test "$2" = "--output_base=/tmp/test path"; then shift 2; fi
case "$*" in
    *modules/rules_demo/metadata.json)
        touch metadata_started
        while test -f block_metadata; do sleep .02; done
        echo '{"versions":["1.0.0"],"homepage":"https://example.invalid/"}'
        exit 0 ;;
esac
case "$1 $2" in
    "info execution_root")
        if test -f fail; then exit 1; fi
        if test -f block; then
            touch waiting
            while test -f block; do sleep .02; done
        fi
        printf 'execution_root: %s/_main\noutput_base: %s/out\nrelease: release 8.0.0\nstarlark-semantics: enable_bzlmod=false\nworkspace: %s\n' "$PWD" "$PWD" "$PWD"
        ;;
    "info build-language"|"help flags-as-proto") ;;
    "query "*)
        if test -f block_query; then
            touch query_waiting
            while test -f block_query; do sleep .02; done
        fi
        echo '//:example'
        echo '//other:kept' ;;
    *) exit 1 ;;
esac
"#).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self(root)
    }

    fn command(&self, subcommand: &str) -> Command {
        let bin = option_env!("CARGO_BIN_EXE_pesto")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("PESTO_BIN").unwrap()));
        let mut cmd = Command::new(bin.canonicalize().unwrap());
        cmd.current_dir(&self.0)
            .env("HOME", &self.0)
            .env("XDG_CACHE_HOME", &self.0)
            .env("PATH", format!("{}:/bin:/usr/bin", self.0.display()))
            .args([subcommand, "--bazel_path"])
            .arg(self.0.join("bazel"));
        cmd
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Client {
    initialized: Value,
    child: Child,
    messages: mpsc::Receiver<Message>,
}

impl Client {
    fn start(ws: &Workspace, args: &[&str]) -> Self {
        Self::initialize(ws, args, json!({"capabilities":{}}))
    }

    fn initialize(ws: &Workspace, args: &[&str], params: Value) -> Self {
        let mut child = ws
            .command("server")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(message)) = Message::read(&mut reader) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            messages,
            initialized: Value::Null,
        };
        client.initialized = client.request(1, "initialize", params);
        client.notify("initialized", json!({}));
        client
    }

    fn notify(&mut self, method: &str, params: Value) {
        Message::Notification(Notification::new(method.into(), params))
            .write(self.child.stdin.as_mut().unwrap())
            .unwrap();
    }

    fn request(&mut self, id: i32, method: &str, params: Value) -> Value {
        Message::Request(Request::new(id.into(), method.into(), params))
            .write(self.child.stdin.as_mut().unwrap())
            .unwrap();
        let start = Instant::now();
        loop {
            let message = self
                .messages
                .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
                .unwrap_or_else(|err| panic!("waiting for {method}: {err}"));
            if let Message::Response(response) = message
                && response.id == id.into()
            {
                return response.response_result.unwrap();
            }
        }
    }

    fn wait_status(&self, state: &str) {
        let start = Instant::now();
        loop {
            let msg = self
                .messages
                .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
                .unwrap_or_else(|err| panic!("waiting for {state}: {err}"));
            if let Message::Notification(note) = msg
                && note.method == "window/logMessage"
                && note.params["message"]
                    .as_str()
                    .is_some_and(|s| s.contains(&format!("Bazel {state}.")))
            {
                return;
            }
        }
    }

    fn check_local_navigation(&mut self, ws: &Workspace) {
        let uri = url::Url::from_file_path(ws.0.join("sample.bzl"))
            .unwrap()
            .to_string();
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri":uri,"languageId":"starlark","version":1,"text":"value = 1\nresult = value\n"
            }}),
        );
        let result = self.request(
            2,
            "textDocument/definition",
            json!({
                "textDocument":{"uri":uri},"position":{"line":1,"character":10}
            }),
        );
        assert_eq!(result[0]["uri"], uri, "{result}");
        assert_eq!(result[0]["range"]["start"]["line"], 0);
    }

    fn shutdown(&mut self) {
        self.request(3, "shutdown", Value::Null);
        self.notify("exit", Value::Null);
        self.child.stdin.take();
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < TIMEOUT, "server did not stop");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn local_navigation_while_bazel_info_is_blocked() {
    let ws = Workspace::new("waiting");
    fs::write(ws.0.join("block"), "").unwrap();
    let mut client = Client::start(&ws, &["--disable_bcr_network"]);
    let start = Instant::now();
    while !ws.0.join("waiting").exists() {
        assert!(start.elapsed() < TIMEOUT, "Bazel did not start");
        thread::sleep(Duration::from_millis(10));
    }
    client.check_local_navigation(&ws);
    client.shutdown();
}

#[test]
fn local_only_never_starts_bazel_or_curl() {
    let ws = Workspace::new("local");
    let status = ws
        .command("check")
        .args(["--local_only", "."])
        .status()
        .unwrap();
    assert!(status.success());
    let mut client = Client::start(
        &ws,
        &["--local_only", "--experimental_enable_label_completions"],
    );
    client.wait_status("partial");
    let module = url::Url::from_file_path(ws.0.join("MODULE.bazel"))
        .unwrap()
        .to_string();
    client.notify("textDocument/didOpen", json!({"textDocument":{
        "uri":module,"languageId":"starlark","version":1,"text":"bazel_dep(name = 'rules_demo', version = '1.0.0')"
    }}));
    client.request(
        10,
        "textDocument/hover",
        json!({"textDocument":{"uri":module},"position":{"line":0,"character":22}}),
    );
    client.check_local_navigation(&ws);
    client.shutdown();
    assert!(!ws.0.join("calls").exists());
    // The historical CLI switch still initializes Bazel.
    assert!(
        ws.command("check")
            .args(["--no_fetch", "."])
            .status()
            .unwrap()
            .success()
    );
    let log = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert!(log.contains("info execution_root"), "{log}");
    assert!(!log.contains(" fetch "), "{log}");
}

#[test]
fn configuration_changes_during_startup_are_coalesced_and_failures_can_retry() {
    let ws = Workspace::new("retry");
    fs::write(ws.0.join("block"), "").unwrap();
    let mut client = Client::start(&ws, &["--disable_bcr_network"]);
    client.wait_status("waiting");
    let start = Instant::now();
    while !ws.0.join("waiting").exists() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(10));
    }
    let uri = url::Url::from_file_path(ws.0.join("MODULE.bazel"))
        .unwrap()
        .to_string();
    let changed = json!({"changes":[{"uri":uri,"type":2}]});
    for _ in 0..10 {
        client.notify("workspace/didChangeWatchedFiles", changed.clone());
    }
    // A round trip ensures the owner processed every change before releasing info.
    client.check_local_navigation(&ws);
    fs::write(ws.0.join("fail"), "").unwrap();
    fs::remove_file(ws.0.join("block")).unwrap();
    client.wait_status("failed");
    fs::remove_file(ws.0.join("fail")).unwrap();
    client.notify("workspace/didChangeWatchedFiles", changed);
    client.wait_status("ready");
    client.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert_eq!(calls.matches("info execution_root").count(), 3, "{calls}");
}

#[test]
fn registry_misses_return_immediately_and_warm_the_cache() {
    let ws = Workspace::new("registry");
    fs::write(ws.0.join("block_metadata"), "").unwrap();
    let mut client = Client::start(&ws, &[]);
    client.wait_status("ready");
    let uri = url::Url::from_file_path(ws.0.join("MODULE.bazel"))
        .unwrap()
        .to_string();
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument":{
            "uri":uri,"languageId":"starlark","version":1,"text":""
        }}),
    );
    client.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":2},
        "contentChanges":[{"text":"bazel_dep(name = 'rules_demo', version = '1.0.0')"}]}),
    );
    let hover = json!({"textDocument":{"uri":uri},"position":{"line":0,"character":22}});
    assert!(
        client
            .request(10, "textDocument/hover", hover.clone())
            .is_null()
    );
    let start = Instant::now();
    while !ws.0.join("metadata_started").exists() {
        assert!(start.elapsed() < TIMEOUT, "no metadata request");
        thread::sleep(Duration::from_millis(10));
    }
    client.check_local_navigation(&ws);
    fs::remove_file(ws.0.join("block_metadata")).unwrap();
    let start = Instant::now();
    loop {
        if !client
            .request(11, "textDocument/hover", hover.clone())
            .is_null()
        {
            break;
        }
        assert!(start.elapsed() < TIMEOUT, "metadata was never available");
        thread::sleep(Duration::from_millis(10));
    }
    client.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert_eq!(
        calls.matches("modules/rules_demo/metadata.json").count(),
        1,
        "{calls}"
    );
}

#[test]
fn explicit_client_root_wins_over_first_folder() {
    let first = Workspace::new("first");
    let second = Workspace::new("second");
    let uri = |ws: &Workspace| url::Url::from_directory_path(&ws.0).unwrap().to_string();
    let mut client = Client::initialize(
        &second,
        &["--disable_bcr_network"],
        json!({
            "capabilities":{}, "rootUri":uri(&second),
            "workspaceFolders":[{"uri":uri(&first),"name":"first"},{"uri":uri(&second),"name":"second"}]
        }),
    );
    client.wait_status("ready");
    client.shutdown();
    assert!(second.0.join("calls").exists());
    assert!(!first.0.join("calls").exists());
}

#[test]
fn initial_target_query_does_not_delay_first_build_save() {
    let ws = Workspace::new("first_build_save");
    let mut client = Client::initialize(
        &ws,
        &[
            "--experimental_enable_label_completions",
            "--disable_bcr_network",
        ],
        json!({"capabilities":{"window":{"workDoneProgress":true}}}),
    );
    let uri = url::Url::from_file_path(ws.0.join("BUILD.bazel"))
        .unwrap()
        .to_string();
    client.notify(
        "textDocument/didOpen",
        json!({"textDocument":{
            "uri":uri,"languageId":"starlark","version":1,"text":""
        }}),
    );
    for n in 0..2 {
        if n == 1 {
            client.notify("textDocument/didSave", json!({"textDocument":{"uri":uri}}));
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let msg = client
                .messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if let Message::Notification(note) = msg
                && note.method == "$/progress"
                && note.params["token"] == "RefreshAllWorkspaceTargets"
                && note.params["value"]["kind"] == "end"
            {
                break;
            }
        }
    }
    client.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    let queries: Vec<_> = calls
        .lines()
        .filter(|line| line.contains(" query "))
        .collect();
    assert_eq!(queries.len(), 2, "{calls}");
    assert!(queries[0].contains("..."));
    assert!(
        queries[1].contains("//:*") && !queries[1].contains("..."),
        "{calls}"
    );
}

#[test]
fn no_fetch_reports_missing_dependencies_without_querying_them() {
    let ws = Workspace::new("no_fetch");
    let mut client = Client::indexed(&ws, &["--no_fetch", "--disable_bcr_network"]);
    client.wait_status("ready");
    let uri = url::Url::from_file_path(ws.0.join("sample.bzl"))
        .unwrap()
        .to_string();
    client.notify("textDocument/didOpen", json!({"textDocument":{
        "uri":uri,"languageId":"starlark","version":1,"text":"load('@missing//:defs.bzl', 'value')\nresult = value\n"
    }}));
    client.wait_status("partial");
    // A user may populate the repository out of band and retry in the status menu.
    let repo = ws.0.join("out/external/missing");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("defs.bzl"), "value = 1\n").unwrap();
    client.request(6, "pesto/retryWorkspace", json!({}));
    assert_eq!(
        client.request(8, "pesto/workspaceStatus", json!({}))["bazel"],
        "ready"
    );
    let resolved = client.request(
        7,
        "pesto/resolveLabel",
        json!({"textDocument":{"uri":uri},"position":{"line":0,"character":9}}),
    );
    assert_eq!(
        resolved["repositoryUri"],
        file_uri(&ws, "out/external/missing")
    );
    assert_eq!(
        resolved["location"]["uri"],
        file_uri(&ws, "out/external/missing/defs.bzl")
    );
    client.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert!(calls.contains("info execution_root"), "{calls}");
    assert!(
        !calls.contains(" query ") && !calls.contains(" fetch "),
        "{calls}"
    );
}

impl Client {
    fn indexed(ws: &Workspace, args: &[&str]) -> Self {
        let client = Self::initialize(
            ws,
            args,
            json!({
                "capabilities":{"workspace":{"workspaceEdit":{"documentChanges":true}}},
                "initializationOptions":{"workspaceIndex":true}
            }),
        );
        assert_eq!(
            client.initialized["capabilities"]["experimental"]["pestoWorkspaceIndex"],
            true
        );
        client
    }

    fn wait_index(&self, state: &str) -> Value {
        let start = Instant::now();
        loop {
            let message = self
                .messages
                .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
                .unwrap();
            if let Message::Notification(note) = message
                && note.method == "pesto/workspaceChanged"
                && note.params["index"] == state
            {
                return note.params;
            }
        }
    }

    fn open(&mut self, uri: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{
                "uri":uri,"languageId":"starlark","version":1,"text":text
            }}),
        );
    }
}

fn file_uri(ws: &Workspace, path: &str) -> String {
    url::Url::from_file_path(ws.0.join(path))
        .unwrap()
        .to_string()
}

#[test]
fn workspace_pages_observe_overlays_and_isolate_nested_roots() {
    let ws = Workspace::new("workspace_pages");
    fs::create_dir_all(ws.0.join("sub")).unwrap();
    fs::write(ws.0.join("sub/MODULE.bazel"), "module(name='other')").unwrap();
    fs::write(ws.0.join("sub/BUILD.bazel"), "filegroup(name='nested')\n").unwrap();
    fs::write(ws.0.join("BUILD.bazel"), "filegroup(name='old')\n").unwrap();
    let mut c = Client::indexed(&ws, &["--local_only"]);
    let status = c.wait_index("ready");
    assert_eq!(status["bazel"], "partial");
    let other = file_uri(&ws, "sub");
    assert!(
        status["repositories"]
            .as_array()
            .unwrap()
            .contains(&json!(other))
    );
    let uri = file_uri(&ws, "BUILD.bazel");
    let text = "filegroup(name='alpha')\nfilegroup(name='beta', srcs=[':alpha'])\n";
    c.open(&uri, text);
    let next = c.wait_index("ready");
    assert!(next["revision"].as_u64() > status["revision"].as_u64());
    let packages = c.request(2, "pesto/targets", json!({}));
    assert_eq!(packages["packages"], json!([""]));
    let page = c.request(
        3,
        "pesto/targets",
        json!({"package":"","offset":1,"limit":1}),
    );
    assert_eq!(page["total"], 2);
    assert_eq!(page["targets"][0]["label"], "//:beta");
    assert_eq!(page["targets"][0]["location"]["uri"], uri);
    assert_eq!(page["targets"][0]["confirmed"], false);
    assert_eq!(page["targets"][0]["rootUri"], status["rootUri"]);
    let search = c.request(4, "pesto/targets", json!({"package":"*","search":"alp"}));
    assert_eq!(search["total"], 1);
    let nested = c.request(5, "pesto/targets", json!({"repository":other,"package":""}));
    assert_eq!(nested["targets"][0]["name"], "nested");
    assert_eq!(nested["targets"][0]["rootUri"], other);
    let cursor = json!({"textDocument":{"uri":uri},"position":{"line":1,"character":4}});
    assert_eq!(c.request(6, "pesto/targetAtCursor", cursor)["name"], "beta");
    let pos = json!({"textDocument":{"uri":uri},"position":{"line":1,"character":34}});
    let info = c.request(7, "pesto/resolveLabel", pos);
    assert_eq!(info["location"]["range"]["start"]["line"], 0, "{info}");
    assert_eq!(info["repositoryUri"], status["rootUri"]);
    c.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
    let old = c.request(8, "pesto/targets", json!({"package":""}));
    assert_eq!(old["total"], 1);
    assert_eq!(old["targets"][0]["name"], "old");
    c.shutdown();
}

#[test]
fn explicit_coverage_and_no_action_for_computed_names() {
    let ws = Workspace::new("coverage");
    let mut c = Client::indexed(&ws, &["--local_only", "--disable_workspace_indexing"]);
    let status = c.request(9, "pesto/workspaceStatus", json!({}));
    assert_eq!(status["index"], "disabled");
    let uri = file_uri(&ws, "BUILD.bazel");
    c.open(&uri, "cc_test(name = 'abc' + '_test')\n");
    let page = c.request(10, "pesto/targets", json!({"package":""}));
    assert_eq!(page["partial"], true);
    assert_eq!(page["total"], 0);
    let pos = json!({"textDocument":{"uri":uri},"position":{"line":0,"character":3}});
    assert!(c.request(11, "pesto/targetAtCursor", pos).is_null());
    let lenses = c.request(
        12,
        "textDocument/codeLens",
        json!({"textDocument":{"uri":uri}}),
    );
    assert!(!lenses.to_string().contains("//:abc"));
    let bzl = file_uri(&ws, "sample.bzl");
    c.open(&bzl, "value = 1\nresult = value\n");
    let ty = c.request(
        13,
        "pesto/inferredType",
        json!({"textDocument":{"uri":bzl},"position":{"line":1,"character":11}}),
    );
    assert!(
        ty.as_str()
            .is_some_and(|s| s.contains("int") || s.contains('1')),
        "{ty}"
    );
    c.shutdown();
}

#[test]
fn edits_keep_the_open_document_uri() {
    let ws = Workspace::new("original_uri");
    let mut c = Client::initialize(
        &ws,
        &["--local_only", "--disable_workspace_indexing"],
        json!({
            "capabilities":{"workspace":{"workspaceEdit":{"documentChanges":true}}}
        }),
    );
    let uri = file_uri(&ws, "sample.bzl").replace("sample.bzl", "%73ample.bzl");
    c.open(&uri, "value = 1\nresult = value\n");
    let edit = c.request(
        9,
        "textDocument/rename",
        json!({
            "textDocument":{"uri":uri},"position":{"line":1,"character":11},"newName":"updated"
        }),
    );
    assert_eq!(edit["documentChanges"][0]["textDocument"]["uri"], uri);
    c.shutdown();
}

#[test]
fn check_and_index_skip_the_same_ignored_trees() {
    let ws = Workspace::new("ignored");
    fs::write(ws.0.join(".bazelignore"), "out/cache/\n").unwrap();
    for dir in ["target", "node_modules", "bazel-bin", "out/cache"] {
        fs::create_dir_all(ws.0.join(dir)).unwrap();
        fs::write(ws.0.join(dir).join("BUILD.bazel"), "bad(\n").unwrap();
    }
    let output = ws
        .command("check")
        .args(["--local_only", "."])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let mut c = Client::indexed(&ws, &["--local_only"]);
    c.wait_index("ready");
    let page = c.request(9, "pesto/targets", json!({"package":"*"}));
    assert_eq!(page["partial"], false);
    c.shutdown();
}

#[test]
fn bazel_startup_args_precede_commands_in_check_and_server() {
    let ws = Workspace::new("startup_args");
    let args = [
        "--bazel_startup_arg=--batch",
        "--bazel_startup_arg=--output_base=/tmp/test path",
    ];
    assert!(
        ws.command("check")
            .args(args)
            .arg(".")
            .status()
            .unwrap()
            .success()
    );
    let mut c = Client::start(&ws, &args);
    c.wait_status("ready");
    c.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert_eq!(
        calls
            .matches("--batch --output_base=/tmp/test path info execution_root")
            .count(),
        2,
        "{calls}"
    );
    assert!(
        calls
            .lines()
            .all(|l| l.contains("--batch --output_base=/tmp/test path "))
    );
}

#[test]
fn check_output_base_is_a_single_bazel_startup_argument() {
    let ws = Workspace::new("check_output_base");
    let args = [
        "--bazel_startup_arg=--batch",
        "--output_base",
        "/tmp/test path",
    ];
    assert!(
        ws.command("check")
            .args(args)
            .args(["--local_only", "."])
            .status()
            .unwrap()
            .success()
    );
    assert!(!ws.0.join("calls").exists());
    let result = ws.command("check").args(args).arg(".").output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert!(calls.contains("info execution_root"), "{calls}");
    assert!(
        calls
            .lines()
            .all(|call| call.contains("--batch --output_base=/tmp/test path ")),
        "{calls}"
    );
}

#[test]
fn check_output_base_rejects_duplicate_startup_options_before_running_bazel() {
    let ws = Workspace::new("check_output_base_duplicate");
    for extra in [
        &["--bazel_startup_arg=--output_base=/tmp/other"][..],
        &[
            "--bazel_startup_arg=--output_base",
            "--bazel_startup_arg=/tmp/other",
        ],
    ] {
        let result = ws
            .command("check")
            .args(["--output_base", "/tmp/test path"])
            .args(extra)
            .arg(".")
            .output()
            .unwrap();
        assert!(!result.status.success());
        let message = String::from_utf8_lossy(&result.stderr);
        assert!(
            message.contains("--output_base") && message.contains("--bazel_startup_arg"),
            "{message}"
        );
        assert!(!ws.0.join("calls").exists());
    }
}

#[test]
fn retry_and_report_missing_or_unresolved_repositories() {
    let ws = Workspace::new("retry_status");
    fs::write(ws.0.join("fail"), "").unwrap();
    let mut c = Client::indexed(&ws, &["--disable_bcr_network"]);
    c.wait_status("failed");
    assert_eq!(
        c.request(2, "pesto/workspaceStatus", json!({}))["bazel"],
        "failed"
    );
    fs::remove_file(ws.0.join("fail")).unwrap();
    assert!(c.request(3, "pesto/retryWorkspace", json!({})).is_null());
    c.wait_status("ready");
    let uri = file_uri(&ws, "BUILD.bazel");
    c.open(&uri, "filegroup(name='foo', srcs=['@unknown//pkg:no'])");
    let info = c.request(
        4,
        "pesto/resolveLabel",
        json!({"textDocument":{"uri":uri},"position":{"line":0,"character":37}}),
    );
    assert_eq!(info["label"], "@unknown//pkg:no");
    assert!(
        info["message"]
            .as_str()
            .is_some_and(|s| s.contains("unknown")),
        "{info}"
    );
    assert!(info["repositoryUri"].is_null());
    c.shutdown();
}

#[test]
fn late_query_never_restores_targets_in_an_edited_package() {
    let ws = Workspace::new("late_query");
    fs::write(ws.0.join("block_query"), "").unwrap();
    let mut c = Client::indexed(
        &ws,
        &[
            "--disable_bcr_network",
            "--experimental_enable_label_completions",
        ],
    );
    let deadline = Instant::now() + TIMEOUT;
    while !ws.0.join("query_waiting").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let uri = file_uri(&ws, "BUILD.bazel");
    c.open(&uri, "filegroup(name='draft')");
    assert_eq!(
        c.request(2, "pesto/targets", json!({"package":""}))["targets"][0]["name"],
        "draft"
    );
    fs::remove_file(ws.0.join("block_query")).unwrap();
    let mut id = 3;
    loop {
        let page = c.request(id, "pesto/targets", json!({"package":"other"}));
        if page["total"] == 1 {
            assert_eq!(page["targets"][0]["confirmed"], true);
            break;
        }
        id += 1;
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let edited = c.request(id + 1, "pesto/targets", json!({"package":""}));
    assert_eq!(edited["total"], 1, "{edited}");
    assert_eq!(edited["targets"][0]["name"], "draft");
    c.shutdown();
}

#[test]
fn symlink_overlay_restores_disk_and_ignored_watcher_stays_out() {
    let ws = Workspace::new("alias_overlay");
    fs::write(ws.0.join("BUILD.bazel"), "filegroup(name='disk')").unwrap();
    std::os::unix::fs::symlink(ws.0.join("BUILD.bazel"), ws.0.join("alias.BUILD")).unwrap();
    let mut c = Client::indexed(&ws, &["--local_only"]);
    c.wait_index("ready");
    let uri = file_uri(&ws, "alias.BUILD");
    c.open(&uri, "filegroup(name='draft')");
    let draft = c.request(2, "pesto/targets", json!({"package":""}));
    assert_eq!(draft["total"], 1);
    assert_eq!(draft["targets"][0]["location"]["uri"], uri);
    c.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
    fs::create_dir(ws.0.join("target")).unwrap();
    fs::write(ws.0.join("target/BUILD"), "filegroup(name='out')").unwrap();
    c.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":file_uri(&ws,"target/BUILD"),"type":1}]}),
    );
    let disk = c.request(3, "pesto/targets", json!({"package":"*"}));
    assert_eq!(disk["total"], 1, "{disk}");
    assert_eq!(disk["targets"][0]["name"], "disk");
    c.shutdown();
}

#[test]
fn bazelignore_change_rescans_without_replacing_open_overlays() {
    let ws = Workspace::new("rescan");
    for pkg in ["before", "after"] {
        fs::create_dir(ws.0.join(pkg)).unwrap();
        fs::write(ws.0.join(pkg).join("BUILD"), "filegroup(name='disk')").unwrap();
    }
    fs::write(ws.0.join(".bazelignore"), "after\n").unwrap();
    let mut c = Client::indexed(&ws, &["--local_only"]);
    c.wait_index("ready");
    c.open(&file_uri(&ws, "BUILD.bazel"), "filegroup(name='draft')");
    c.wait_index("ready");
    fs::write(ws.0.join(".bazelignore"), "before\n").unwrap();
    c.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":file_uri(&ws,".bazelignore"),"type":2}]}),
    );
    c.wait_index("ready");
    let page = c.request(2, "pesto/targets", json!({"package":"*"}));
    assert_eq!(page["total"], 2, "{page}");
    assert_eq!(page["targets"][0]["name"], "draft");
    assert_eq!(page["targets"][1]["package"], "after");
    c.shutdown();
}

#[test]
fn watched_build_refreshes_query_evidence_only_for_disk_contents() {
    fn wait_query(c: &Client) {
        let start = Instant::now();
        loop {
            let msg = c
                .messages
                .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
                .unwrap();
            if let Message::Notification(n) = msg
                && n.method == "$/progress"
                && n.params["token"] == "RefreshAllWorkspaceTargets"
                && n.params["value"]["kind"] == "end"
            {
                break;
            }
        }
    }
    for overlay in [false, true] {
        let ws = Workspace::new(if overlay {
            "watched_open"
        } else {
            "watched_disk"
        });
        let mut c = Client::initialize(
            &ws,
            &[
                "--experimental_enable_label_completions",
                "--disable_bcr_network",
            ],
            json!({
                "capabilities":{"window":{"workDoneProgress":true}},
                "initializationOptions":{"workspaceIndex":true}
            }),
        );
        wait_query(&c);
        let uri = file_uri(&ws, "BUILD.bazel");
        if overlay {
            c.open(&uri, "filegroup(name='draft')");
        }
        fs::write(ws.0.join("BUILD.bazel"), "filegroup(name='example')").unwrap();
        c.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes":[{"uri":uri,"type":2}]}),
        );
        wait_query(&c);
        let page = c.request(2, "pesto/targets", json!({"package":""}));
        assert_eq!(page["total"], 1, "{page}");
        assert_eq!(page["targets"][0]["confirmed"], !overlay, "{page}");
        assert_eq!(
            page["targets"][0]["name"],
            if overlay { "draft" } else { "example" }
        );
        c.shutdown();
    }
}

#[path = "workspace_io/explain.rs"]
mod explain;
#[path = "workspace_io/stubs.rs"]
mod stubs;

#[test]
fn cli_preview_catches_fallthrough_without_changing_normal_check() {
    let ws = Workspace::new("preview_fallthrough");
    fs::write(
        ws.0.join("sample.bzl"),
        "def maybe(flag):\n    # type: (bool) -> int\n    if flag:\n        return 42\n",
    )
    .unwrap();
    let run = |extra: &[&str]| {
        ws.command("check")
            .arg("--local_only")
            .args(extra)
            .arg("sample.bzl")
            .output()
            .unwrap()
    };
    let normal = run(&[]);
    assert!(normal.status.success(), "{normal:?}");
    let preview = run(&["--preview_diagnostics"]);
    let messages = String::from_utf8_lossy(&preview.stdout);
    assert!(
        messages.contains("None") && messages.contains("int"),
        "{preview:?}"
    );
}
