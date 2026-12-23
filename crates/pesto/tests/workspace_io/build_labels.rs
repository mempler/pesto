use std::fs;

use serde_json::Value;
use serde_json::json;

use super::Client;
use super::Workspace;
use super::file_uri;

const LIB: &str =
    "# CLI helper.\nfilegroup(\n    name = 'tool-v2.sh',\n    srcs = ['helper.sh'],\n)\n";

fn project(name: &str, links: bool) -> (Workspace, Client) {
    let ws = Workspace::new(name);
    fs::create_dir(ws.0.join("lib")).unwrap();
    fs::write(ws.0.join("lib/BUILD.bazel"), LIB).unwrap();
    let client = Client::initialize(
        &ws,
        &["--local_only"],
        json!({
            "capabilities":{"textDocument":{"definition":{"linkSupport":links}}},
            "initializationOptions":{"workspaceIndex":true}
        }),
    );
    client.wait_index("ready");
    (ws, client)
}

fn span(line: u32, start: usize, end: usize) -> Value {
    json!({"start":{"line":line,"character":start},"end":{"line":line,"character":end}})
}

fn cursor(uri: &str, line: u32, character: usize) -> Value {
    json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}})
}

#[test]
fn completion_replaces_only_the_target_with_utf16_offsets() {
    let (ws, mut client) = project("label_completion", false);
    let uri = file_uri(&ws, "BUILD.bazel");
    let prefix = "filegroup(name='🌱', srcs=['//lib:";
    let start = prefix.encode_utf16().count();
    client.open(&uri, &format!("{prefix}tool-v1.sh'])\n"));
    let items = client.request(10, "textDocument/completion", cursor(&uri, 0, start + 5));
    let item = items
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["label"] == "tool-v2.sh")
        .unwrap();
    assert_eq!(
        item["textEdit"],
        json!({
            "newText":"tool-v2.sh","range":span(0, start, start + "tool-v1.sh".len())
        })
    );
    assert_eq!(item["detail"], "filegroup //lib:tool-v2.sh");
    assert!(
        item["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("CLI helper.")
    );
    client.shutdown();
}

#[test]
fn complete_while_typing_a_build_label_before_the_closing_quote() {
    let (ws, mut client) = project("incomplete_label", false);
    let uri = file_uri(&ws, "BUILD.bazel");
    let src = "filegroup(name='cli', srcs=['//lib:tool-";
    client.open(&uri, src);
    let mut params = cursor(&uri, 0, src.len());
    params["context"] = json!({"triggerKind":2, "triggerCharacter":"-"});
    let items = client.request(10, "textDocument/completion", params);
    assert_eq!(
        items[0]["textEdit"],
        json!({"range":span(0, src.find("tool").unwrap(), src.len()),"newText":"tool-v2.sh"}),
        "{items}"
    );
    client.shutdown();
}

#[test]
fn navigation_preserves_the_rule_span_and_selects_only_the_name() {
    let (ws, mut client) = project("label_links", true);
    let uri = file_uri(&ws, "BUILD.bazel");
    let src = "alias(name='cli', actual='//lib:tool-v2.sh')";
    client.open(&uri, src);
    let start = src.find("'//lib").unwrap();
    let links = client.request(10, "textDocument/definition", cursor(&uri, 0, start + 8));
    assert_eq!(links[0]["targetUri"], file_uri(&ws, "lib/BUILD.bazel"));
    assert_eq!(
        links[0]["targetRange"]["start"],
        json!({"line":1, "character":0})
    );
    assert_eq!(
        links[0]["targetRange"]["end"],
        json!({"line":4, "character":1})
    );
    assert_eq!(links[0]["targetSelectionRange"], span(2, 12, 22));
    assert_eq!(
        links[0]["originSelectionRange"],
        span(0, start, src.len() - 1)
    );
    client.shutdown();
}

#[test]
fn plain_locations_prefer_the_declared_rule_over_a_same_named_file() {
    let (ws, mut client) = project("label_file_collision", false);
    fs::write(ws.0.join("lib/tool-v2.sh"), "").unwrap();
    let uri = file_uri(&ws, "BUILD.bazel");
    let text = "alias(name='cli', actual='//lib:tool-v2.sh')";
    client.open(&uri, text);
    let pos = cursor(&uri, 0, text.find("tool").unwrap());
    for method in ["textDocument/definition", "textDocument/declaration"] {
        let locations = client.request(10, method, pos.clone());
        assert_eq!(
            locations,
            json!([{
                "uri":file_uri(&ws, "lib/BUILD.bazel"), "range":span(2, 12, 22)
            }]),
            "{method}"
        );
    }
    let links = client.request(
        11,
        "textDocument/documentLink",
        json!({"textDocument":{"uri":uri}}),
    );
    assert_eq!(
        links[0]["target"],
        format!("{}#L3,13", file_uri(&ws, "lib/BUILD.bazel"))
    );
    client.shutdown();
}

#[test]
fn clickable_target_uses_the_raw_label_range() {
    let (ws, mut client) = project("escaped_label", false);
    let uri = file_uri(&ws, "BUILD.bazel");
    let src = r"alias(name='cli', actual='//lib:tool\x2dv2.sh')";
    client.open(&uri, src);
    let links = client.request(
        10,
        "textDocument/documentLink",
        json!({"textDocument":{"uri":uri}}),
    );
    assert_eq!(
        links[0]["range"],
        span(0, src.find("//").unwrap(), src.rfind('\'').unwrap())
    );
    client.shutdown();
}

#[test]
fn relative_label_in_bzl_resolves_in_the_defining_package() {
    let (ws, mut client) = project("relative_bzl", false);
    client.open(
        &file_uri(&ws, "BUILD.bazel"),
        "filegroup(name='tool-v2.sh')\nfilegroup(name='root-only')\n",
    );
    let uri = file_uri(&ws, "lib/defs.bzl");
    client.open(&uri, "TOOL = Label(':tool-v2.sh')\n");
    let pos = cursor(&uri, 0, 17);
    let hover = client.request(10, "textDocument/hover", pos.clone());
    assert!(
        hover["contents"]["value"]
            .as_str()
            .is_some_and(|s| s.contains("//lib:tool-v2.sh")),
        "{hover}"
    );
    let locations = client.request(11, "textDocument/definition", pos.clone());
    assert_eq!(locations[0]["uri"], file_uri(&ws, "lib/BUILD.bazel"));
    let items = client.request(12, "textDocument/completion", pos);
    let items = items.as_array().unwrap();
    let item = items.iter().find(|i| i["label"] == "tool-v2.sh").unwrap();
    assert_eq!(item["detail"], "filegroup //lib:tool-v2.sh");
    assert_eq!(
        item["textEdit"],
        json!({"range":span(0, 15, 25), "newText":"tool-v2.sh"})
    );
    assert!(!items.iter().any(|i| i["label"] == "root-only"));
    client.shutdown();
}

#[test]
fn label_like_text_in_tags_does_not_create_editor_actions() {
    let (ws, mut client) = project("label_tag", false);
    let uri = file_uri(&ws, "BUILD.bazel");
    let src = "filegroup(name='cli', tags=['//lib:tool-v2.sh'])";
    client.open(&uri, src);
    let pos = cursor(&uri, 0, src.find("tool").unwrap() + 1);
    let links = client.request(
        10,
        "textDocument/documentLink",
        json!({"textDocument":{"uri":uri}}),
    );
    assert_eq!(links, json!([]));
    for method in ["textDocument/completion", "textDocument/definition"] {
        assert_eq!(
            client.request(11, method, pos.clone()),
            json!([]),
            "{method}"
        );
    }
    assert!(client.request(12, "textDocument/hover", pos).is_null());
    client.shutdown();
}

#[test]
fn only_the_label_side_of_a_dictionary_is_navigable() {
    let (ws, mut client) = project("label_dict", false);
    fs::write(ws.0.join("defs.bzl"),
        "def _impl(ctx):\n    pass\nimage = rule(implementation=_impl, attrs={'files':attr.label_keyed_string_dict()})\n",
    ).unwrap();
    let uri = file_uri(&ws, "BUILD.bazel");
    let src = "image(name='disk', files={'//lib:tool-v2.sh': '//lib:tool-v2.sh'})";
    client.open(&uri, &format!("load(':defs.bzl', 'image')\n{src}\n"));
    let key = cursor(&uri, 1, src.find("tool").unwrap());
    let value = cursor(&uri, 1, src.rfind("tool").unwrap());
    let target = client.request(8, "pesto/targetAtCursor", key.clone());
    assert_eq!(target["label"], "//lib:tool-v2.sh");
    let owner = client.request(9, "pesto/targetAtCursor", value.clone());
    assert_eq!(owner["label"], "//:disk");
    let hover = client.request(10, "textDocument/hover", key);
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("CLI helper.")
    );
    assert!(
        client
            .request(11, "textDocument/hover", value.clone())
            .is_null()
    );
    assert_eq!(
        client.request(12, "textDocument/definition", value),
        json!([])
    );
    client.shutdown();
}
