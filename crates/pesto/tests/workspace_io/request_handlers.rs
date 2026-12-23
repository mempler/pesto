use std::fs;

use serde_json::Value;
use serde_json::json;

use super::Client;
use super::Workspace;
use super::file_uri;

fn position(uri: &str, line: u32, character: usize) -> Value {
    json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}})
}

fn span(line: u32, start: usize, end: usize) -> Value {
    json!({"start":{"line":line,"character":start},"end":{"line":line,"character":end}})
}

#[test]
fn navigation_and_edits_share_the_open_uri_and_utf16_positions() {
    let ws = Workspace::new("request-utf16");
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let uri = file_uri(&ws, "sample.bzl").replace("sample.bzl", "%73ample.bzl");
    let prefix = "values = ['🍋', ";
    client.open(&uri, &format!("fruit = 1\n{prefix}fruit]\n"));
    let start = prefix.encode_utf16().count();
    let cursor = position(&uri, 1, start + 1);
    let usage = span(1, start, start + 5);
    let prepared = client.request(2, "textDocument/prepareRename", cursor.clone());
    assert_eq!(prepared["range"], usage);
    assert_eq!(prepared["placeholder"], "fruit");
    let mut params = cursor.clone();
    params["context"] = json!({"includeDeclaration": false});
    let refs = client.request(3, "textDocument/references", params);
    assert_eq!(refs, json!([{"uri":uri,"range":usage}]));
    let highlights = client.request(4, "textDocument/documentHighlight", cursor.clone());
    assert!(
        highlights
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["range"] == usage)
    );
    let mut params = cursor;
    params["newName"] = json!("citrus");
    let edits = client.request(5, "textDocument/rename", params);
    let change = &edits["documentChanges"][0];
    assert_eq!(change["textDocument"], json!({"uri":uri,"version":1}));
    assert!(
        change["edits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["range"] == usage && e["newText"] == "citrus")
    );
    client.shutdown();
}

#[test]
fn both_call_directions_use_the_callers_line_index() {
    let ws = Workspace::new("request-hierarchy");
    fs::write(ws.0.join("helper.bzl"), "def leaf():\n    return 1\n").unwrap();
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let uri = file_uri(&ws, "sample.bzl");
    let prefix = "    return ['🐝', ";
    client.open(
        &uri,
        &format!("load(':helper.bzl', 'leaf')\ndef caller():\n{prefix}leaf()]\n"),
    );
    let start = prefix.encode_utf16().count();
    let items = client.request(2, "textDocument/prepareCallHierarchy", position(&uri, 1, 5));
    let outgoing = client.request(3, "callHierarchy/outgoingCalls", json!({"item":items[0]}));
    let leaf = &outgoing[0]["to"];
    assert_eq!(leaf["uri"], file_uri(&ws, "helper.bzl"));
    assert_eq!(leaf["selectionRange"], span(0, 4, 8));
    assert_eq!(
        outgoing[0]["fromRanges"],
        json!([span(2, start, start + 4)])
    );
    let incoming = client.request(4, "callHierarchy/incomingCalls", json!({"item":leaf}));
    assert_eq!(incoming[0]["from"], items[0]);
    assert_eq!(incoming[0]["fromRanges"], outgoing[0]["fromRanges"]);
    client.shutdown();
}

#[test]
fn builtin_symbols_are_readable_but_file_only_requests_are_empty() {
    let ws = Workspace::new("request-virtual");
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let uri = "pesto-builtin://bazel/globals/bzl.bzl";
    let text = client.request(2, "pesto/virtualDocument", json!({"uri":uri}));
    let line = text
        .as_str()
        .unwrap()
        .lines()
        .position(|l| l.starts_with("def rule("))
        .unwrap();
    let cursor = position(uri, line as u32, 5);
    let symbols = client.request(3, "textDocument/documentSymbol", cursor.clone());
    let rule = symbols
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "rule")
        .unwrap();
    assert_eq!(rule["selectionRange"], span(line as u32, 4, 8));
    for method in [
        "textDocument/definition",
        "textDocument/declaration",
        "textDocument/typeDefinition",
    ] {
        assert_eq!(
            client.request(4, method, cursor.clone()),
            json!([]),
            "{method}"
        );
    }
    for method in [
        "textDocument/completion",
        "textDocument/prepareRename",
        "textDocument/semanticTokens/full",
    ] {
        assert!(
            client.request(5, method, cursor.clone()).is_null(),
            "{method}"
        );
    }
    for method in ["pesto/showHir", "pesto/showSyntaxTree"] {
        assert_eq!(client.request(6, method, cursor.clone()), "");
    }
    client.shutdown();
}

#[test]
fn missing_documents_and_invalid_positions_do_not_produce_partial_results() {
    let ws = Workspace::new("request-missing");
    let mut client = Client::indexed(&ws, &["--local_only"]);
    client.wait_index("ready");
    let uri = file_uri(&ws, "sample.bzl");
    client.open(&uri, "a = 1\n");
    let absent = position(&file_uri(&ws, "absent.bzl"), 0, 0);
    assert_eq!(client.request(2, "pesto/showHir", absent.clone()), "");
    assert!(
        client
            .request(3, "textDocument/documentSymbol", absent)
            .is_null()
    );
    let mut selection = json!({"textDocument":{"uri":uri},"positions":[{"line":0,"character":0},{"line":99,"character":0}]});
    assert!(
        client
            .request(4, "textDocument/selectionRange", selection.clone())
            .is_null()
    );
    selection["positions"].as_array_mut().unwrap().pop();
    assert_eq!(
        client
            .request(5, "textDocument/selectionRange", selection)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let invalid = json!({"textDocument":{"uri":uri}, "range":span(99, 0, 1)});
    for method in [
        "textDocument/inlayHint",
        "textDocument/semanticTokens/range",
    ] {
        assert!(
            client.request(6, method, invalid.clone()).is_null(),
            "{method}"
        );
    }
    let error = client
        .request_result(7, "textDocument/hover", position("untitled:other", 0, 0))
        .unwrap_err();
    assert!(error.message.contains("not a file"), "{error:?}");
    client.shutdown();
}
