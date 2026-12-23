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
    "query "*) echo '//:example' ;;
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
        let mut client = Self { child, messages };
        client.request(1, "initialize", params);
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
}

#[test]
fn no_fetch_reports_missing_dependencies_without_querying_them() {
    let ws = Workspace::new("no_fetch");
    let mut client = Client::start(&ws, &["--no_fetch", "--disable_bcr_network"]);
    client.wait_status("ready");
    let uri = url::Url::from_file_path(ws.0.join("sample.bzl"))
        .unwrap()
        .to_string();
    client.notify("textDocument/didOpen", json!({"textDocument":{
        "uri":uri,"languageId":"starlark","version":1,"text":"load('@missing//:defs.bzl', 'value')\nresult = value\n"
    }}));
    client.wait_status("partial");
    client.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert!(calls.contains("info execution_root"), "{calls}");
    assert!(
        !calls.contains(" query ") && !calls.contains(" fetch "),
        "{calls}"
    );
}
