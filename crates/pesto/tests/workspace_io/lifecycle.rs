use std::fs;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use serde_json::Value;
use serde_json::json;

use super::Client;
use super::TIMEOUT;
use super::Workspace;

fn exit(client: &mut Client) -> std::process::ExitStatus {
    client.notify("exit", Value::Null);
    client.child.stdin.take();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = client.child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "server did not stop");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn shutdown_ignores_late_notifications_and_rejects_new_requests() {
    let ws = Workspace::new("shutdown_drain");
    let mut client = Client::start(&ws, &["--local_only"]);
    assert!(client.request(2, "shutdown", Value::Null).is_null());
    client.notify("$/cancelRequest", json!({"id": 20}));
    let error = client
        .request_result(3, "workspace/symbol", json!({"query":"x"}))
        .unwrap_err();
    assert_eq!(error.code, lsp_server::ErrorCode::InvalidRequest as i32);
    assert!(exit(&mut client).success());
}

#[test]
fn exit_without_shutdown_reports_an_abnormal_disconnect() {
    let ws = Workspace::new("exit_before_shutdown");
    let mut client = Client::start(&ws, &["--local_only"]);
    assert_eq!(exit(&mut client).code(), Some(1));
}

#[test]
fn repeated_retry_does_not_supersede_a_valid_initialization() {
    let ws = Workspace::new("retry_while_loading");
    fs::write(ws.0.join("block"), "").unwrap();
    let mut client = Client::indexed(&ws, &["--disable_bcr_network"]);
    let deadline = Instant::now() + TIMEOUT;
    while !ws.0.join("waiting").exists() {
        assert!(Instant::now() < deadline, "Bazel info did not start");
        thread::sleep(Duration::from_millis(10));
    }
    for id in 2..6 {
        client.request(id, "pesto/retryWorkspace", json!({}));
    }
    assert_eq!(
        client.request(6, "pesto/workspaceStatus", json!({}))["bazel"],
        "waiting"
    );
    fs::remove_file(ws.0.join("block")).unwrap();
    client.wait_status("ready");
    client.shutdown();
    let calls = fs::read_to_string(ws.0.join("calls")).unwrap();
    assert_eq!(calls.matches("info execution_root").count(), 1, "{calls}");
}

#[test]
fn initialize_respects_provider_switches_and_opt_in_features_independently() {
    let ws = Workspace::new("client_capabilities");
    let mut client = Client::initialize(
        &ws,
        &[
            "--local_only",
            "--disable_inlay_hints",
            "--disable_semantic_tokens",
            "--disable_code_lens",
        ],
        json!({"capabilities":{}, "initializationOptions": {
            "workspaceIndex":"true", "builtinVirtualDocs":true, "unused":{"version":1}
        }}),
    );
    let providers = &client.initialized["capabilities"];
    for key in [
        "inlayHintProvider",
        "semanticTokensProvider",
        "codeLensProvider",
    ] {
        assert!(providers[key].is_null(), "{key}");
    }
    assert_eq!(providers["hoverProvider"], true);
    let error = client
        .request_result(2, "pesto/workspaceStatus", json!({}))
        .unwrap_err();
    assert_eq!(error.code, lsp_server::ErrorCode::MethodNotFound as i32);
    client.shutdown();
}

#[test]
fn local_only_keeps_its_policy_across_retry_and_watched_configuration() {
    let ws = Workspace::new("local_policy");
    let mut client = Client::indexed(
        &ws,
        &[
            "--local_only",
            "--experimental_enable_label_completions",
            "--disable_workspace_indexing",
        ],
    );
    let uri = super::file_uri(&ws, ".bazelrc");
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":uri,"type":2}]}),
    );
    client.request(2, "pesto/retryWorkspace", json!({}));
    let status = client.request(3, "pesto/workspaceStatus", json!({}));
    assert_eq!(status["bazel"], "partial");
    assert_eq!(status["index"], "disabled");
    client.check_local_navigation(&ws);
    client.shutdown();
    assert!(!ws.0.join("calls").exists());
}
