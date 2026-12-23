use std::fs;
use std::time::Instant;

use lsp_server::Message;
use serde_json::json;

use super::Client;
use super::TIMEOUT;
use super::Workspace;
use super::file_uri;

#[test]
fn saved_and_removed_stubs_recheck_unchanged_open_buffers() {
    let ws = Workspace::new("reload-stubs");
    let dir = ws.0.join("types");
    fs::create_dir(&dir).unwrap();
    let stub = dir.join("api.pyi");
    let stub_uri = file_uri(&ws, "types/api.pyi");
    let uri = file_uri(&ws, "sample.bzl");
    fs::write(&stub, "EXTRA = 1  # type: int\n").unwrap();
    let mut client = Client::indexed(
        &ws,
        &["--local_only", "--stub_paths", dir.to_str().unwrap()],
    );
    client.open(&uri, "value = EXTRA + 1\n");
    let check = |client: &mut Client, id: i32, expected: &str, errors: bool| {
        let start = Instant::now();
        loop {
            let msg = client
                .messages
                .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
                .unwrap_or_else(|e| panic!("waiting for diagnostics with {expected}: {e}"));
            if let Message::Notification(note) = msg
                && note.method == "textDocument/publishDiagnostics"
                && note.params["uri"] == uri
                && note.params["diagnostics"].as_array().unwrap().is_empty() != errors
            {
                break;
            }
        }
        let params = json!({"textDocument":{"uri":uri},"position":{"line":0,"character":10}});
        assert_eq!(client.request(id, "pesto/inferredType", params), expected);
    };
    check(&mut client, 2, "int", false);
    fs::write(&stub, "EXTRA = 'changed'  # type: string\n").unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":stub_uri,"type":2}]}),
    );
    check(&mut client, 3, "string", true);
    fs::write(&stub, "EXTRA = 2  # type: int\n").unwrap();
    client.notify(
        "textDocument/didSave",
        json!({"textDocument":{"uri":stub_uri}}),
    );
    check(&mut client, 4, "int", false);
    fs::remove_file(&stub).unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":stub_uri,"type":3}]}),
    );
    check(&mut client, 5, "Unbound", true);
    client.shutdown();
}
