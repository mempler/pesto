use std::path::PathBuf;
use std::sync::Arc;

use pesto_bazel::APIContext;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::LoadItemCandidate;
use pesto_common::ResolvedPath;
use pesto_ide::Analysis;
use pesto_ide::Change;
use pesto_ide::FileLoader;
use pesto_ide::FilePosition;
use pesto_ide::InferenceOptions;
use pesto_ide::InlayHintKind;
use pesto_ide::LoadFileResult;
use pesto_ide::LocationLink;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;

struct EmptyFileLoader;

impl FileLoader for EmptyFileLoader {
    fn resolve_path(&self, _path: &str, _from: FileId) -> anyhow::Result<Option<ResolvedPath>> {
        Ok(None)
    }

    fn load_file(&self, _path: &str, _from: FileId) -> anyhow::Result<Option<LoadFileResult>> {
        Ok(None)
    }

    fn list_load_candidates(
        &self,
        _path: &str,
        _from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        Ok(None)
    }

    fn resolve_build_file(&self, _file_id: FileId) -> Option<String> {
        None
    }

    fn resolve_file_label(&self, _file_id: FileId) -> Option<String> {
        None
    }

    fn resolve_package_dir(&self, _file_id: FileId) -> Option<PathBuf> {
        None
    }
}

fn make_analysis_with_cursor(fixture: &str) -> (Analysis, FilePosition, String) {
    let cursor = fixture
        .find("$0")
        .expect("fixture must contain $0 cursor marker");
    let mut code = fixture.to_string();
    code.replace_range(cursor..cursor + 2, "");
    let pos = TextSize::from(u32::try_from(cursor).unwrap());
    let mut analysis = Analysis::new(
        Arc::new(EmptyFileLoader),
        InferenceOptions {
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
    let file_id = FileId(0);
    let mut change = Change::default();
    change.create_file(
        file_id,
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code.clone(),
    );
    analysis.apply_change(change);
    (analysis, FilePosition { file_id, pos }, code)
}

fn make_analysis(code: &str) -> (Analysis, FileId) {
    let mut analysis = Analysis::new(
        Arc::new(EmptyFileLoader),
        InferenceOptions {
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
    let file_id = FileId(0);
    let mut change = Change::default();
    change.create_file(
        file_id,
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code.to_string(),
    );
    analysis.apply_change(change);
    (analysis, file_id)
}

#[test]
fn test_kwargs_forwarded_and_inferred_completions() {
    // 1. Forwarded keyword completions exclude already-passed and hardcoded kwargs.
    let (analysis, pos, _) = make_analysis_with_cursor(
        r#"
def inner(name, count = 1, label = ""):
    pass

def wrap(name, **kwargs):
    inner(name = name, label = "fixed", **kwargs)

wrap(name = "a", $0)
"#,
    );
    let items = analysis
        .snapshot()
        .completions(pos, None, false)
        .unwrap()
        .unwrap();
    let count_item = items
        .iter()
        .find(|i| i.label == "count=")
        .expect("expected forwarded count= completion");
    assert_eq!(count_item.detail.as_deref(), Some("int"));
    assert!(items.iter().all(|i| i.label != "name="));
    assert!(items.iter().all(|i| i.label != "label="));

    // 2. When wrapper pops a key before passing it explicitly, suggest that key.
    let (analysis, pos, _) = make_analysis_with_cursor(
        r#"
def inner(name, count = 1, label = ""):
    pass

def wrap(name, **kwargs):
    label = kwargs.pop("label", "")
    inner(name = name, label = label, **kwargs)

wrap(name = "a", $0)
"#,
    );
    let items = analysis
        .snapshot()
        .completions(pos, None, false)
        .unwrap()
        .unwrap();
    assert!(items.iter().any(|i| i.label == "label="));
    assert!(items.iter().any(|i| i.label == "count="));

    // 3. Body-inferred kwargs key completions.
    let (analysis, pos, _) = make_analysis_with_cursor(
        r#"
def connect(**kwargs):
    h = kwargs.get("host", "localhost")
    p = kwargs.pop("port", 8080)
    return (h, p)

connect($0)
"#,
    );
    let items = analysis
        .snapshot()
        .completions(pos, None, false)
        .unwrap()
        .unwrap();
    let host_item = items
        .iter()
        .find(|i| i.label == "host=")
        .expect("expected host= completion");
    assert_eq!(host_item.detail.as_deref(), Some("string"));
    let port_item = items
        .iter()
        .find(|i| i.label == "port=")
        .expect("expected port= completion");
    assert_eq!(port_item.detail.as_deref(), Some("int"));

    // 4. Dict-key completions on index, .get, .pop, .setdefault, and `in`.
    let cases = [
        r#"def f(**kwargs):
    _ = kwargs.get("host", "localhost")
    _ = kwargs.pop("port", 8080)
    _ = kwargs["$0"]
"#,
        r#"def f(**kwargs):
    _ = kwargs.get("host", "localhost")
    _ = kwargs.pop("port", 8080)
    _ = kwargs.get("$0")
"#,
        r#"def f(**kwargs):
    _ = kwargs.get("host", "localhost")
    _ = kwargs.pop("port", 8080)
    _ = kwargs.pop("$0")
"#,
        r#"def f(**kwargs):
    _ = kwargs.get("host", "localhost")
    _ = kwargs.pop("port", 8080)
    _ = kwargs.setdefault("$0")
"#,
        r#"def f(**kwargs):
    _ = kwargs.get("host", "localhost")
    _ = kwargs.pop("port", 8080)
    _ = "$0" in kwargs
"#,
    ];
    for case in cases {
        let (analysis, pos, _) = make_analysis_with_cursor(case);
        let items = analysis
            .snapshot()
            .completions(pos, None, false)
            .unwrap()
            .unwrap();
        let host = items
            .iter()
            .find(|i| i.label == "host")
            .unwrap_or_else(|| panic!("missing host key completion in:\n{case}"));
        assert_eq!(host.detail.as_deref(), Some("string"));
        let port = items
            .iter()
            .find(|i| i.label == "port")
            .unwrap_or_else(|| panic!("missing port key completion in:\n{case}"));
        assert_eq!(port.detail.as_deref(), Some("int"));
    }
}

#[test]
fn test_kwargs_hover() {
    // Hover on forwarded keyword argument.
    let (analysis, pos, _) = make_analysis_with_cursor(
        r#"
def inner(name, count = 1):
    """Inner helper.

    Args:
        count (int): Number of items.
    """
    pass

def wrap(name, **kwargs):
    inner(name = name, **kwargs)

wrap(name = "a", cou$0nt = 2)
"#,
    );
    let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
    let text = &hover.contents.value;
    assert!(
        text.contains("(parameter) count: int"),
        "unexpected hover: {text}"
    );
    assert!(
        text.contains("Number of items."),
        "unexpected hover: {text}"
    );
    assert!(
        text.contains("*Forwarded via `**kwargs`*"),
        "unexpected hover: {text}"
    );

    // Hover on **kwargs parameter shows known keys.
    let (analysis, pos, _) = make_analysis_with_cursor(
        r#"
def connect(**kwa$0rgs):
    h = kwargs.get("host", "localhost")
    p = kwargs.pop("port", 8080)
    return (h, p)
"#,
    );
    let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
    let text = &hover.contents.value;
    assert!(text.contains("**Keys**"), "unexpected hover: {text}");
    assert!(
        text.contains("`host`: `string`"),
        "unexpected hover: {text}"
    );
    assert!(text.contains("`port`: `int`"), "unexpected hover: {text}");
}

#[test]
fn test_kwargs_goto_definition() {
    // Jump through wrapper to inner function's parameter definition.
    let (analysis, pos, code) = make_analysis_with_cursor(
        r#"
def inner(name, count = 1):
    pass

def wrap(name, **kwargs):
    inner(name = name, **kwargs)

wrap(name = "a", cou$0nt = 2)
"#,
    );
    let locs = analysis
        .snapshot()
        .goto_definition(pos, false)
        .unwrap()
        .unwrap();
    assert_eq!(locs.len(), 1);
    let LocationLink::Local {
        target_selection_range,
        ..
    } = &locs[0]
    else {
        panic!("expected local location link");
    };
    let start: usize = target_selection_range.start().into();
    let end: usize = target_selection_range.end().into();
    assert!(
        code[start..end].starts_with("count"),
        "expected jump to count param, got {:?}",
        &code[start..end]
    );

    // Fallback to wrapper's **kwargs parameter for non-forwarded key.
    let (analysis, pos, code) = make_analysis_with_cursor(
        r#"
def connect(**kwargs):
    return kwargs.get("host", "localhost")

connect(ho$0st = "x")
"#,
    );
    let locs = analysis
        .snapshot()
        .goto_definition(pos, false)
        .unwrap()
        .unwrap();
    assert_eq!(locs.len(), 1);
    let LocationLink::Local {
        target_selection_range,
        ..
    } = &locs[0]
    else {
        panic!("expected local location link");
    };
    let start: usize = target_selection_range.start().into();
    let end: usize = target_selection_range.end().into();
    assert!(
        code[start..end].contains("kwargs"),
        "expected fallback jump to **kwargs, got {:?}",
        &code[start..end]
    );
}

#[test]
fn test_kwargs_signature_help() {
    let (analysis, pos, _) = make_analysis_with_cursor(
        r#"
def foo(a, **kwargs):
    pass

d = {"x": 1}
foo(1, **d$0)
foo(1, b = 2)
"#,
    );
    let help = analysis.snapshot().signature_help(pos).unwrap().unwrap();
    let sig = &help.signatures[0];
    assert_eq!(sig.label, "def foo(a: int, **kwargs: int) -> None");
    assert_eq!(sig.active_parameter, Some(1));
}

#[test]
fn test_kwargs_inlay_hints() {
    let code = r#"
def homo(**kwargs):
    kwargs["a"] = 1

def unused(**kwargs):
    pass
"#;
    let (analysis, file_id) = make_analysis(code);
    let range = TextRange::new(
        TextSize::from(0),
        TextSize::from(u32::try_from(code.len()).unwrap()),
    );
    let hints = analysis
        .snapshot()
        .inlay_hints(file_id, range)
        .unwrap()
        .unwrap();
    let type_labels: Vec<&str> = hints
        .iter()
        .filter(|h| h.kind == InlayHintKind::Type && !h.label.starts_with(" -> "))
        .map(|h| h.label.as_str())
        .collect();
    assert_eq!(type_labels, vec![": int"]);
}
