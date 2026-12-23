use serde_json::json;

use super::Client;
use super::Workspace;
use super::file_uri;

#[test]
fn explanations_preserve_the_inferred_type_and_track_document_edits() {
    let ws = Workspace::new("explain");
    let mut client = Client::indexed(&ws, &["--local_only"]);
    assert_eq!(
        client.initialized["capabilities"]["experimental"]["pestoTypeExplanation"],
        true
    );
    let uri = file_uri(&ws, "sample.bzl").replace("sample.bzl", "%73ample.bzl");
    let params = json!({"textDocument":{"uri":uri},"position":{"line":1,"character":12}});
    client.open(&uri, "def identity(value):\n    return value\n");
    let ty = client.request(2, "pesto/inferredType", params.clone());
    let explanation = client.request(3, "pesto/explainType", params.clone());
    assert_eq!(ty, "Unknown");
    assert_eq!(explanation["inferredType"], ty);
    assert_eq!(explanation["declaration"]["uri"], uri);
    assert_eq!(
        explanation["declaration"]["range"]["start"],
        json!({"line":0,"character":13})
    );
    assert!(
        explanation["unknownReason"]
            .as_str()
            .is_some_and(|s| s.contains("parameter")),
        "{explanation}"
    );

    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument":{"uri":uri,"version":2},
            "contentChanges":[{"text":"def identity(value = 42):\n    return value\n"}]
        }),
    );
    let ty = client.request(4, "pesto/inferredType", params.clone());
    let explanation = client.request(5, "pesto/explainType", params);
    assert_eq!(ty, "int");
    assert_eq!(explanation["inferredType"], ty);
    assert!(explanation["unknownReason"].is_null());
    assert!(
        explanation["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().is_some_and(|s| s.contains("default"))),
        "{explanation}"
    );
    assert!(
        client
            .request(
                6,
                "pesto/explainType",
                json!({"textDocument":{"uri":uri},"position":{"line":55,"character":7}})
            )
            .is_null()
    );
    client.shutdown();
}

#[test]
fn rule_fields_explain_the_declared_input_and_context_projection() {
    let ws = Workspace::new("explain-rule");
    let mut client = Client::indexed(&ws, &["--local_only"]);
    let uri = file_uri(&ws, "image.bzl");
    client.open(
        &uri,
        "def _impl(ctx):\n    n = ctx.attr.size_mb\n    tool = ctx.executable._mkdisk\n\
         image = rule(implementation = _impl, attrs = {\n\
         'size_mb': attr.int(default = 64),\n\
         '_mkdisk': attr.label(executable = True, cfg = 'exec', mandatory = True),\n\
         })\n",
    );
    for (line, character, ty, source, projection) in [
        (1, 19, "int", "int", "attr"),
        (2, 29, "File", "Label", "executable"),
    ] {
        let result = client.request(
            10 + line,
            "pesto/explainType",
            json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}}),
        );
        assert_eq!(result["inferredType"], ty, "{result}");
        assert_eq!(result["declaration"]["range"]["start"]["line"], line + 3);
        let evidence = result["evidence"].to_string();
        assert!(
            evidence.contains("attribute")
                && evidence.contains(source)
                && evidence.contains(projection),
            "{evidence}"
        );
    }
    client.shutdown();
}
