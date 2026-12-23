//! Compare warm analysis against a newly constructed database at every input change.
use std::sync::Arc;

use pesto_bazel::APIContext;
use pesto_common::Diagnostic;
use pesto_common::FileId;
use pesto_common::FileInfo;

use crate::Analysis;
use crate::Change;
use crate::FilePosition;
use crate::LoadFileResult;
use crate::SimpleFileLoader;

mod concurrency;
mod incremental;

fn info(api_context: APIContext) -> FileInfo {
    FileInfo {
        api_context,
        is_external: false,
    }
}

fn inspect(analysis: &Analysis, text: &str) -> (Option<String>, Vec<Diagnostic>) {
    let snapshot = analysis.snapshot();
    let pos = FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(text.rfind(" = ").unwrap() + 4)
            .unwrap()
            .into(),
    };
    let ty = snapshot.inferred_type(pos).unwrap();
    let diagnostics = snapshot.diagnostics(FileId(0)).unwrap();
    assert_eq!(snapshot.inferred_type(pos).unwrap(), ty);
    assert_eq!(snapshot.diagnostics(FileId(0)).unwrap(), diagnostics);
    (ty, diagnostics)
}

fn create(files: &[(APIContext, &str)]) -> (Analysis, Arc<SimpleFileLoader>) {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut change = Change::default();
    for (i, (api, text)) in files.iter().enumerate() {
        change.create_file(
            FileId(u32::try_from(i).unwrap()),
            info(api.clone()),
            (*text).into(),
        );
    }
    analysis.apply_change(change);
    (analysis, loader)
}

#[test]
fn replacing_builtin_and_stub_definitions_invalidates_existing_results() {
    let main = "out = setting\n";
    let setup = || create(&[(APIContext::Bzl, main)]).0;
    let install = |analysis: &mut Analysis, ty: &str| {
        let globals =
            pesto_test_util::make_test_builtins(Vec::<&str>::new(), vec![("setting", ty)], vec![]);
        analysis.set_builtin_defs(globals, Default::default());
    };
    let mut warm = setup();
    install(&mut warm, "int");
    assert_eq!(inspect(&warm, main).0.as_deref(), Some("int"));
    install(&mut warm, "string");
    let mut cold = setup();
    install(&mut cold, "string");
    assert_eq!(inspect(&warm, main), inspect(&cold, main));
}

#[test]
fn attaching_and_switching_preludes_invalidates_unchanged_build_files() {
    let main = "out = exported\n";
    let setup = || {
        create(&[
            (APIContext::Build, main),
            (APIContext::Prelude, "exported = 1\n"),
            (APIContext::Prelude, "exported = 'x'\n"),
        ])
        .0
    };
    let mut warm = setup();
    assert!(!inspect(&warm, main).1.is_empty());
    for id in [FileId(1), FileId(2)] {
        warm.set_bazel_prelude_file(id);
        let mut cold = setup();
        cold.set_bazel_prelude_file(id);
        assert!(inspect(&cold, main).1.is_empty());
        assert_eq!(inspect(&warm, main), inspect(&cold, main));
    }
}

const MAIN: &str = "load('//:lib.bzl', 'value')\nout = value\n";
fn bind(loader: &SimpleFileLoader, path: &str, id: FileId) {
    loader.0.insert(
        path.into(),
        LoadFileResult {
            file_id: id,
            info: info(APIContext::Bzl),
            contents: None,
        },
    );
}

fn setup_lib(body: Option<&str>) -> (Analysis, Arc<SimpleFileLoader>) {
    let mut files = vec![(APIContext::Bzl, MAIN)];
    if let Some(text) = body {
        files.push((APIContext::Bzl, text));
    }
    let (analysis, loader) = create(&files);
    bind(&loader, "//:main.bzl", FileId(0));
    if body.is_some() {
        bind(&loader, "//:lib.bzl", FileId(1));
    }
    (analysis, loader)
}

#[test]
fn edit_cycle_delete_and_reopen_match_cold_importer() {
    let (mut warm, loader) = setup_lib(Some("value = 1\n"));
    assert_eq!(
        inspect(&warm, MAIN).0,
        inspect(&setup_lib(Some("value = 1\n")).0, MAIN).0
    );
    let mut present = true;
    for body in [
        Some("value = 'now a string'\n"),
        Some("load('//:main.bzl', 'out')\nvalue = out\n"),
        Some("value = [1]\n"),
        None,
        Some("value = 21\n"),
    ] {
        let mut change = Change::default();
        match body {
            Some(text) if present => change.update_file(FileId(1), text.into()),
            Some(text) => {
                bind(&loader, "//:lib.bzl", FileId(1));
                change.create_file(FileId(1), info(APIContext::Bzl), text.into());
            }
            None => {
                loader.0.remove("//:lib.bzl");
                change.remove_file(FileId(1));
            }
        }
        warm.apply_change(change);
        present = body.is_some();
        let cold = setup_lib(body).0;
        assert_eq!(inspect(&warm, MAIN), inspect(&cold, MAIN), "{body:?}");
    }
}

#[test]
fn repository_remapping_changes_loaded_type_without_editing_importer() {
    let setup = || {
        create(&[
            (APIContext::Bzl, MAIN),
            (APIContext::Bzl, "value = 1\n"),
            (APIContext::Bzl, "value = False\n"),
        ])
    };
    let (mut warm, loader) = setup();
    bind(&loader, "//:lib.bzl", FileId(1));
    let before = inspect(&warm, MAIN);
    bind(&loader, "//:lib.bzl", FileId(2));
    warm.invalidate_type_inference();
    let (cold, loader) = setup();
    bind(&loader, "//:lib.bzl", FileId(2));
    assert_ne!(before.0, inspect(&cold, MAIN).0);
    assert_eq!(inspect(&warm, MAIN), inspect(&cold, MAIN));
}

#[test]
fn prelude_snapshot_cannot_repopulate_the_next_revision() {
    let main = "out = exported\n";
    let (mut analysis, _) = create(&[
        (APIContext::Build, main),
        (APIContext::Prelude, "exported = 1\n"),
        (APIContext::Prelude, "exported = 'x'\n"),
    ]);
    analysis.set_bazel_prelude_file(FileId(1));
    let before = inspect(&analysis, main);
    let previous = analysis.snapshot();
    analysis.set_bazel_prelude_file(FileId(2));
    let pos = FilePosition {
        file_id: FileId(0),
        pos: 7.into(),
    };
    assert_eq!(previous.inferred_type(pos).unwrap(), before.0);
    assert_ne!(inspect(&analysis, main).0, before.0);
}

#[test]
fn checked_exports_and_lazy_imports_agree_including_redefinitions() {
    for lib in [
        "value = 1\nvalue = 'latest'\n",
        "def value(x = 1):\n    return x\n",
        "value = missing\n",
    ] {
        let (warm, _) = setup_lib(Some(lib));
        let diagnostics = warm.snapshot().diagnostics(FileId(1)).unwrap();
        let (cold, _) = setup_lib(Some(lib));
        assert_eq!(inspect(&warm, MAIN), inspect(&cold, MAIN), "{lib}");
        assert_eq!(cold.snapshot().diagnostics(FileId(1)).unwrap(), diagnostics);
        assert!(warm.inference_stats().contains("export_hits=1"), "{lib}");
    }
}

#[test]
fn hover_first_preserves_diagnostics_and_type_ignore() {
    let main = "ignored = missing  # type: ignore\nout = missing\n";
    let (hover_first, _) = create(&[(APIContext::Bzl, main)]);
    let (check_first, _) = create(&[(APIContext::Bzl, main)]);
    let expected = check_first.snapshot().diagnostics(FileId(0)).unwrap();
    assert_eq!(expected.len(), 1);
    assert_eq!(inspect(&hover_first, main).1, expected);
}
