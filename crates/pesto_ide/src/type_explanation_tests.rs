use pesto_hir::Fixture;

use crate::Analysis;
use crate::FilePosition;
use crate::TypeExplanation;

fn explain(code: &str) -> TypeExplanation {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let file_id = fixture.add_file(&mut analysis.db, "//pkg:defs.bzl", code);
    let (_, pos) = fixture.cursor_pos.unwrap();
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let snapshot = analysis.snapshot();
    let result = snapshot
        .explain_type(FilePosition { file_id, pos })
        .unwrap()
        .unwrap();
    let plain = snapshot
        .inferred_type(FilePosition { file_id, pos })
        .unwrap()
        .unwrap();
    assert_eq!(result.inferred_type, plain);
    result
}

#[test]
fn guarded_value_distinguishes_the_declared_type_from_the_narrowed_type() {
    let info = explain(
        "def f(x):\n    # type: (int | None) -> int\n    if x == None:\n        return 0\n    return x$0\n",
    );
    assert_eq!(info.inferred_type, "int");
    assert_eq!(u32::from(info.declaration.unwrap().range.start()), 6);
    let evidence = info.evidence.join(" ");
    assert!(
        evidence.contains("None") && evidence.contains("narrow"),
        "{evidence}"
    );
    assert!(info.unknown_reason.is_none());
}

#[test]
fn parameter_evidence_distinguishes_usage_callers_and_missing_constraints() {
    let body = explain("def suffix(val$0ue):\n    return value + '_suffix'\n");
    assert!(
        body.evidence
            .iter()
            .any(|e| e.contains("body") && e.contains("string")),
        "{:?}",
        body.evidence
    );
    let used = explain("def identity(value):\n    return va$0lue\nresult = identity(42)\n");
    assert!(
        used.evidence
            .iter()
            .any(|e| e.contains("caller") && e.contains("int")),
        "{:?}",
        used.evidence
    );
    let unused = explain("def identity(value):\n    return va$0lue\n");
    assert!(
        unused
            .unknown_reason
            .as_deref()
            .is_some_and(|s| s.contains("parameter"))
    );
    let explicit = explain("def f(x):\n    # type: (Unknown) -> Unknown\n    return x$0\n");
    assert!(
        explicit
            .unknown_reason
            .as_deref()
            .is_some_and(|s| s.contains("annotation"))
    );
}

#[test]
fn explanation_resolves_an_imported_binding_and_reports_an_unavailable_load() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let dep = fixture.add_file(&mut analysis.db, "//pkg:dep.bzl", "item = 42\n");
    let file_id = fixture.add_file(
        &mut analysis.db,
        "//pkg:defs.bzl",
        "load('//pkg:dep.bzl', 'item')\nx = it$0em\n",
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let snapshot = analysis.snapshot();
    let loaded = snapshot
        .explain_type(FilePosition { file_id, pos })
        .unwrap()
        .unwrap();
    assert_eq!(loaded.declaration.unwrap().file_id, dep);
    assert!(loaded.evidence.iter().any(|e| e.contains("//pkg:dep.bzl")));
    let missing = explain("load('//pkg:missing.bzl', 'item')\nx = it$0em\n");
    assert!(
        missing
            .unknown_reason
            .as_deref()
            .is_some_and(|s| s.contains("//pkg:missing.bzl"))
    );
}
