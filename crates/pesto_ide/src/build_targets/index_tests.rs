use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::ResolvedPath;
use pesto_hir::Fixture;

use crate::Analysis;
use crate::Change;
use crate::FilePosition;

fn add_build(fixture: &mut Fixture, analysis: &mut Analysis, path: &str, text: &str) -> FileId {
    fixture.add_file_with_options(
        &mut analysis.db,
        path,
        text,
        FileInfo {
            api_context: APIContext::Build,
            is_external: false,
        },
    )
}

#[test]
fn target_pages_distinguish_syntax_from_query_outputs_and_drop_stale_confirmations() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let id = add_build(
        &mut fixture,
        &mut analysis,
        "//pkg:BUILD.bazel",
        r#"
cc_test(name = "abc" + "_test")
macro_call(name = "input")
filegroup(name = "data")
"#,
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    analysis.set_all_workspace_targets(vec![
        "//pkg:abc_test".into(),
        "//pkg:data".into(),
        "//other:generated".into(),
    ]);
    {
        let snapshot = analysis.snapshot();
        assert!(snapshot.target_index_incomplete().unwrap());
        assert_eq!(
            snapshot.target_page("", None, "", 1, 1).unwrap().packages,
            ["pkg"]
        );
        let page = snapshot.target_page("", Some("pkg"), "", 0, 2).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.targets.len(), 2);
        assert_eq!(page.targets[0].name, "abc_test");
        assert!(page.targets[0].confirmed && page.targets[0].declaration.is_none());
        assert_eq!(page.targets[1].name, "data");
        assert!(page.targets[1].confirmed && page.targets[1].declaration.is_some());
        assert!(
            snapshot
                .workspace_target("", "pkg", "abc")
                .unwrap()
                .is_none()
        );
        let search = snapshot.target_page("", Some("*"), "INPUT", 0, 10).unwrap();
        assert_eq!(search.total, 1);
        assert!(!search.targets[0].confirmed);
        assert_eq!(search.targets[0].rule_kind.as_deref(), Some("macro_call"));
        assert_eq!(search.targets[0].declaration.as_ref().unwrap().file_id, id);
    }
    let mut change = Change::default();
    change.update_file(id, "cc_binary(name='new')".into());
    analysis.apply_change(change);
    let snapshot = analysis.snapshot();
    assert!(!snapshot.target_index_incomplete().unwrap());
    assert_eq!(
        snapshot
            .target_page("", Some("pkg"), "", 0, 10)
            .unwrap()
            .total,
        1
    );
    assert!(
        snapshot
            .workspace_target("", "other", "generated")
            .unwrap()
            .unwrap()
            .confirmed
    );
    let target = snapshot
        .target_at_cursor(FilePosition {
            file_id: id,
            pos: 2.into(),
        })
        .unwrap()
        .unwrap();
    assert_eq!(target.name, "new");
}

#[test]
fn replacing_a_file_discards_its_references_and_reverse_loads_together() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let dep = fixture.add_file(&mut analysis.db, "//pkg:defs.bzl", "symbol = 1");
    let lib = add_build(
        &mut fixture,
        &mut analysis,
        "//pkg:BUILD",
        "cc_library(name='l$0ib')",
    );
    let consumer = add_build(
        &mut fixture,
        &mut analysis,
        "//app:BUILD",
        r#"
load("//pkg:defs.bzl", "symbol")
cc_binary(name="consumer", deps=["//pkg:lib"])
"#,
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    let origin = FilePosition { file_id: lib, pos };
    loader.add_files_from_fixture(&analysis.db, &fixture);
    {
        let snapshot = analysis.snapshot();
        assert_eq!(
            snapshot.find_references(origin, false).unwrap().unwrap()[0].file_id,
            consumer
        );
        assert_eq!(snapshot.reverse_loads(dep).unwrap()[0].file_id, consumer);
        assert!(
            snapshot
                .code_lens(lib)
                .unwrap()
                .unwrap()
                .iter()
                .any(|lens| lens.title == "1 reference")
        );
    }
    let mut change = Change::default();
    change.update_file(consumer, "cc_binary(name='draft')".into());
    analysis.apply_change(change);
    {
        let snapshot = analysis.snapshot();
        assert!(
            snapshot
                .find_references(origin, false)
                .unwrap()
                .unwrap_or_default()
                .is_empty()
        );
        assert!(snapshot.reverse_loads(dep).unwrap().is_empty());
        assert_eq!(snapshot.code_lens(lib).unwrap().unwrap().len(), 1);
        assert!(
            snapshot
                .workspace_target("", "app", "consumer")
                .unwrap()
                .is_none()
        );
        assert!(
            snapshot
                .workspace_target("", "app", "draft")
                .unwrap()
                .is_some()
        );
    }
    let mut change = Change::default();
    change.remove_file(consumer);
    analysis.apply_change(change);
    assert_eq!(
        analysis
            .snapshot()
            .target_page("", None, "", 0, 10)
            .unwrap()
            .packages,
        ["pkg"]
    );
}

#[test]
fn target_identity_and_rename_include_the_repository() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let main = add_build(
        &mut fixture,
        &mut analysis,
        "//pkg:BUILD",
        "cc_test(name='te$0st')",
    );
    add_build(
        &mut fixture,
        &mut analysis,
        "@@nested//pkg:BUILD",
        "cc_test(name='test')",
    );
    add_build(
        &mut fixture,
        &mut analysis,
        "@@nested//app:BUILD",
        "test_suite(name='nested', tests=['//pkg:test'])",
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    loader.add_files_from_fixture(&analysis.db, &fixture);
    analysis.set_all_workspace_targets(vec!["//pkg:generated".into()]);
    let snapshot = analysis.snapshot();
    assert_eq!(snapshot.target_repositories().unwrap(), ["", "nested"]);
    assert_eq!(
        snapshot
            .target_page("nested", Some("pkg"), "", 0, 10)
            .unwrap()
            .total,
        1
    );
    assert_eq!(snapshot.code_lens(main).unwrap().unwrap().len(), 2);
    let edits = snapshot
        .rename(FilePosition { file_id: main, pos }, "other")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].0, main);
}

#[test]
fn code_lens_indexes_each_file_once_across_many_targets() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let mut text = String::new();
    for i in 0..8 {
        writeln!(text, "filegroup(name='t{i}')").unwrap();
    }
    let main = add_build(&mut fixture, &mut analysis, "//pkg:BUILD", &text);
    let consumers = text.replacen("name='t0'", "name='t0', srcs=['//pkg:t0']", 1);
    for i in 0..999 {
        add_build(
            &mut fixture,
            &mut analysis,
            &format!("//p{i}:BUILD"),
            &consumers,
        );
    }
    loader.add_files_from_fixture(&analysis.db, &fixture);
    for _ in 0..3 {
        let lenses = analysis.snapshot().code_lens(main).unwrap().unwrap();
        assert_eq!(lenses.len(), 9);
        assert_eq!(lenses[1].title, "999 references");
    }
    assert_eq!(analysis.db.workspace_index.rebuild_count(), 1000);
    let mut change = Change::default();
    change.update_file(main, text + "filegroup(name='last')\n");
    analysis.apply_change(change);
    assert_eq!(
        analysis.snapshot().code_lens(main).unwrap().unwrap().len(),
        10
    );
    assert_eq!(analysis.db.workspace_index.rebuild_count(), 1001);
}

#[test]
fn package_query_replacement_is_scoped_and_preserves_previous_snapshots() {
    let (mut analysis, _) = Analysis::new_for_test();
    analysis.set_all_workspace_targets(vec![
        "//:root".into(),
        "//pkg:old".into(),
        "//pkg/sub:child".into(),
    ]);
    let previous = analysis.snapshot();
    analysis.replace_package_targets(
        &["pkg".into()],
        vec![
            "//pkg:new".into(),
            "//other:wrong".into(),
            "@foreign//pkg:wrong".into(),
        ],
    );
    let current = analysis.snapshot();
    assert!(
        previous
            .workspace_target("", "pkg", "old")
            .unwrap()
            .is_some()
    );
    assert!(
        current
            .workspace_target("", "pkg", "old")
            .unwrap()
            .is_none()
    );
    assert!(
        current
            .workspace_target("", "pkg", "new")
            .unwrap()
            .unwrap()
            .confirmed
    );
    assert_eq!(
        current.target_page("", Some("*"), "", 0, 10).unwrap().total,
        3
    );
    assert!(current.workspace_target("", "", "root").unwrap().is_some());
    assert!(
        current
            .workspace_target("", "pkg/sub", "child")
            .unwrap()
            .is_some()
    );
}

#[test]
fn inferred_type_returns_plain_type_at_usage() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let file_id = fixture.add_file(
        &mut analysis.db,
        "//pkg:defs.bzl",
        "def f(value):\n    # type: (int) -> int\n    return va$0lue\n",
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    loader.add_files_from_fixture(&analysis.db, &fixture);
    for pos in [pos, 7.into()] {
        assert_eq!(
            analysis
                .snapshot()
                .inferred_type(FilePosition { file_id, pos })
                .unwrap()
                .as_deref(),
            Some("int")
        );
    }
}

#[test]
fn target_actions_follow_select_values_without_allowing_a_partial_rename() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    add_build(
        &mut fixture,
        &mut analysis,
        "//lib:BUILD",
        "filegroup(name='input')",
    );
    let id = add_build(
        &mut fixture,
        &mut analysis,
        "//app:BUILD",
        "filegroup(name='app', srcs=select({'//conditions:default': ['//lib:in$0put']}))",
    );
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let pos = FilePosition {
        file_id: id,
        pos: fixture.cursor_pos.unwrap().1,
    };
    let snapshot = analysis.snapshot();
    let target = snapshot.target_at_cursor(pos).unwrap().unwrap();
    assert_eq!(target.name, "input");
    assert!(snapshot.prepare_rename(pos).unwrap().is_none());
    assert!(snapshot.rename(pos, "renamed").unwrap().unwrap().is_none());
}

#[test]
fn target_actions_follow_joined_inputs_but_ignore_glob_patterns() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let src = "filegroup(name='input')\nfilegroup(name='app', srcs=glob(['input']) + [':input'])";
    let file_id = add_build(&mut fixture, &mut analysis, "//app:BUILD", src);
    loader.add_files_from_fixture(&analysis.db, &fixture);
    let snapshot = analysis.snapshot();
    for (needle, expected) in [(":input", "input"), ("['input']", "app")] {
        let pos = FilePosition {
            file_id,
            pos: (src.find(needle).unwrap() as u32 + 2).into(),
        };
        let target = snapshot.target_at_cursor(pos).unwrap().unwrap();
        assert_eq!(target.name, expected, "{needle}");
        assert!(snapshot.prepare_rename(pos).unwrap().is_none());
    }
}

#[test]
fn label_at_cursor_can_select_query_only_outputs_without_authorizing_rename() {
    let (mut analysis, loader) = Analysis::new_for_test();
    let mut fixture = Fixture::new(&mut analysis.db);
    let id = add_build(
        &mut fixture,
        &mut analysis,
        "//app:BUILD",
        "filegroup(name='app', srcs=['//lib:g$0enerated'])",
    );
    let (_, pos) = fixture.cursor_pos.unwrap();
    let cursor = FilePosition { file_id: id, pos };
    loader.add_files_from_fixture(&analysis.db, &fixture);
    analysis.set_all_workspace_targets(vec!["//lib:generated".into()]);
    let snapshot = analysis.snapshot();
    let target = snapshot.target_at_cursor(cursor).unwrap().unwrap();
    assert_eq!(target.name, "generated");
    assert!(target.confirmed && target.declaration.is_none());
    assert!(snapshot.prepare_rename(cursor).unwrap().is_none());
}

#[test]
fn rename_rejects_uneditable_repository_references_without_merging_equal_names() {
    for (declaration, reference, ambiguous) in [
        ("@@nested//pkg:BUILD", "@@nested//pkg:lib", true),
        ("@@nested//pkg:BUILD", "@nested//pkg:lib", true),
        ("@@nested+//pkg:BUILD", "@nested//pkg:lib", true),
        ("//pkg:BUILD", "@unrelated//pkg:lib", false),
        ("//pkg:BUILD", "@@nested//pkg:lib", false),
        ("//pkg:BUILD", "@//pkg:lib", true),
        ("//pkg:BUILD", "@@//pkg:lib", true),
        ("@@nested//pkg:BUILD", "@//pkg:lib", false),
    ] {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let id = add_build(
            &mut fixture,
            &mut analysis,
            declaration,
            "filegroup(name='l$0ib')",
        );
        add_build(
            &mut fixture,
            &mut analysis,
            "@@nested//app:BUILD",
            &format!("filegroup(name='app', srcs=['{reference}'])"),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (_, pos) = fixture.cursor_pos.unwrap();
        let snapshot = analysis.snapshot();
        let result = snapshot
            .rename(FilePosition { file_id: id, pos }, "other")
            .unwrap();
        assert_eq!(result.is_err(), ambiguous, "{declaration}, {reference}");
    }
}

#[test]
fn resolving_an_external_build_on_demand_does_not_index_it_as_local() {
    struct Loader;
    impl crate::FileLoader for Loader {
        fn resolve_path(&self, path: &str, _: FileId) -> anyhow::Result<Option<ResolvedPath>> {
            let build_file = if path.starts_with('@') {
                FileId(1)
            } else {
                FileId(2)
            };
            Ok(Some(ResolvedPath::BuildTarget {
                build_file,
                target: "lib".to_owned(),
                contents: Some("filegroup(name='lib')".to_owned()),
            }))
        }

        fn load_file(&self, _: &str, _: FileId) -> anyhow::Result<Option<crate::LoadFileResult>> {
            Ok(None)
        }

        fn list_load_candidates(
            &self,
            _: &str,
            _: FileId,
        ) -> anyhow::Result<Option<Vec<pesto_common::LoadItemCandidate>>> {
            Ok(None)
        }

        fn resolve_build_file(&self, _: FileId) -> Option<String> {
            Some("pkg".to_owned())
        }

        fn resolve_file_label(&self, _: FileId) -> Option<String> {
            None
        }

        fn resolve_package_dir(&self, _: FileId) -> Option<PathBuf> {
            None
        }

        fn workspace_root(&self) -> Option<PathBuf> {
            Some("/ws".into())
        }

        fn file_path(&self, file_id: FileId) -> Option<PathBuf> {
            Some(
                if file_id == FileId(1) {
                    "/external/pkg/BUILD"
                } else {
                    "/ws/pkg/BUILD"
                }
                .into(),
            )
        }
    }

    let analysis = Analysis::new(Arc::new(Loader), Default::default());
    let snapshot = analysis.snapshot();
    snapshot
        .db
        .resolve_path("@other//pkg:lib", FileId(0))
        .unwrap();
    assert!(
        snapshot
            .db
            .get_file(FileId(1))
            .unwrap()
            .is_external(&*snapshot.db)
    );
    assert!(
        snapshot
            .workspace_target("", "pkg", "lib")
            .unwrap()
            .is_none()
    );
    snapshot.db.resolve_path("//pkg:lib", FileId(0)).unwrap();
    let local = snapshot
        .workspace_target("", "pkg", "lib")
        .unwrap()
        .unwrap();
    assert_eq!(local.declaration.unwrap().file_id, FileId(2));
}
