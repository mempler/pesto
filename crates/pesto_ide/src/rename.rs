use std::collections::BTreeMap;

use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_syntax::TextRange;

use crate::Database;
use crate::FileEdits;
use crate::FilePosition;
use crate::build_targets;
use crate::completions::TextEdit;
use crate::find_references::OccurrenceKind;
use crate::find_references::find_symbol_occurrences;

const STARLARK_KEYWORDS: &[&str] = &[
    "and", "break", "continue", "def", "elif", "else", "for", "if", "in", "lambda", "load", "not",
    "or", "pass", "return", "True", "False", "None",
];

fn is_valid_starlark_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    !STARLARK_KEYWORDS.contains(&name)
}

fn is_valid_bazel_target_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '\\' | '/' | ':' | '"' | '\''))
}

pub(crate) fn prepare_rename(db: &Database, pos: FilePosition) -> Option<(TextRange, String)> {
    if let Some(file) = db.get_file(pos.file_id) {
        match file.api_context(db) {
            pesto_bazel::APIContext::Bazelrc => return crate::bazelrc::prepare_rename(db, pos),
            pesto_bazel::APIContext::Bazeliskrc => return None,
            _ => {}
        }
    }
    if let Some(res) = find_symbol_occurrences(db, pos, false, false) {
        return Some((res.target_range, res.name.as_str().to_string()));
    }
    let (_, name, range) = build_targets::target_at_position(db, pos)?;
    Some((range, name))
}

pub(crate) fn rename(
    db: &Database,
    pos: FilePosition,
    new_name: &str,
) -> Result<Option<FileEdits>, String> {
    if let Some(file) = db.get_file(pos.file_id) {
        match file.api_context(db) {
            pesto_bazel::APIContext::Bazelrc => return crate::bazelrc::rename(db, pos, new_name),
            pesto_bazel::APIContext::Bazeliskrc => return Ok(None),
            _ => {}
        }
    }
    if let Some(local_res) = find_symbol_occurrences(db, pos, false, false) {
        if !is_valid_starlark_ident(new_name) {
            return Err(format!("\"{new_name}\" is not a valid Starlark identifier"));
        }
        let res = if local_res.is_local_load_rename {
            local_res
        } else {
            find_symbol_occurrences(db, pos, true, false).unwrap_or(local_res)
        };

        let mut by_file: BTreeMap<FileId, Vec<TextEdit>> = BTreeMap::new();
        for occ in res.occurrences {
            let new_text = match occ.kind {
                OccurrenceKind::Ident => new_name.to_string(),
                OccurrenceKind::DirectLoadItem { original_name } => {
                    if res.is_local_load_rename {
                        format!("{new_name} = \"{}\"", original_name.as_str())
                    } else {
                        format!("\"{new_name}\"")
                    }
                }
                OccurrenceKind::AliasedLoadItemString { .. } => format!("\"{new_name}\""),
            };
            let edits = by_file.entry(occ.file_id).or_default();
            if !edits.iter().any(|e| e.range == occ.range) {
                edits.push(TextEdit {
                    range: occ.range,
                    new_text,
                });
            }
        }

        return validated_edits(db, by_file).map(Some);
    }

    if let Some((pkg, name, _)) = build_targets::target_at_position(db, pos) {
        if !is_valid_bazel_target_name(new_name) {
            return Err(format!("\"{new_name}\" is not a valid Bazel target name"));
        }
        let refs = build_targets::references_for_rename(db, pos.file_id, &pkg, &name, new_name)?;
        let mut by_file: BTreeMap<FileId, Vec<TextEdit>> = BTreeMap::new();
        for r in refs {
            let new_text = match r.kind {
                build_targets::TargetRefKind::DeclarationName
                | build_targets::TargetRefKind::BareRelative => new_name.to_string(),
                build_targets::TargetRefKind::ColonRelative => format!(":{new_name}"),
                build_targets::TargetRefKind::ExplicitPackage { pkg }
                | build_targets::TargetRefKind::ImplicitPackage { pkg } => {
                    format!("//{pkg}:{new_name}")
                }
            };
            let edits = by_file.entry(r.file_id).or_default();
            if !edits.iter().any(|e| e.range == r.range) {
                edits.push(TextEdit {
                    range: r.range,
                    new_text,
                });
            }
        }
        return validated_edits(db, by_file).map(Some);
    }

    if !is_valid_starlark_ident(new_name) {
        return Err(format!("\"{new_name}\" is not a valid Starlark identifier"));
    }
    Ok(None)
}

fn validated_edits(
    db: &Database,
    mut by_file: BTreeMap<FileId, Vec<TextEdit>>,
) -> Result<FileEdits, String> {
    for (&id, edits) in &mut by_file {
        let file = db.get_file(id).ok_or("Missing source for rename")?;
        let source = file.contents(db);
        let mut updated = String::with_capacity(source.len());
        let mut previous_end = 0;
        edits.sort_by_key(|e| e.range.start());
        for edit in edits {
            let start = usize::from(edit.range.start());
            let end = usize::from(edit.range.end());
            updated.push_str(
                source
                    .get(previous_end..start)
                    .ok_or("Overlapping or invalid rename edits")?,
            );
            updated.push_str(&edit.new_text);
            previous_end = end;
        }
        updated.push_str(source.get(previous_end..).ok_or("Invalid rename range")?);
        let mut valid = true;
        pesto_syntax::parse_module(&updated, &mut |_| valid = false);
        if !valid {
            return Err("Cannot rename safely while an affected file has syntax errors".into());
        }
    }
    Ok(by_file.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use pesto_hir::Fixture;

    use crate::Analysis;
    use crate::FilePosition;

    fn apply_edits(source: &str, edits: &[crate::TextEdit]) -> String {
        let mut out = source.to_string();
        let mut file_edits = edits.to_vec();
        file_edits.sort_by_key(|a| std::cmp::Reverse(a.range.start()));
        for edit in file_edits {
            let start: usize = edit.range.start().into();
            let end: usize = edit.range.end().into();
            out.replace_range(start..end, &edit.new_text);
        }
        out
    }

    #[test]
    fn test_rename_variable() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
foo = 1
bar = f$0oo + 2
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let edits = analysis
            .snapshot()
            .rename(pos, "baz")
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            apply_edits("\nfoo = 1\nbar = foo + 2\n", &edits[0].1),
            "\nbaz = 1\nbar = baz + 2\n"
        );
    }

    #[test]
    fn test_rename_direct_load_item() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
load("//:defs.bzl", "f$0oo")
foo()
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let edits = analysis
            .snapshot()
            .rename(pos, "my_foo")
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            apply_edits("\nload(\"//:defs.bzl\", \"foo\")\nfoo()\n", &edits[0].1),
            "\nload(\"//:defs.bzl\", my_foo = \"foo\")\nmy_foo()\n"
        );
    }

    #[test]
    fn test_rename_cross_file() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let defs_src = "def old_fn():\n    pass\n";
        let user1_src = "load(\"//:defs.bzl\", \"old_fn\")\nold_fn()\n";
        let user2_src = "load(\"//:defs.bzl\", my_alias = \"old_fn\")\nmy_alias()\n";
        let defs_id = fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            "def old$0_fn():\n    pass\n",
        );
        let user1_id = fixture.add_file(&mut analysis.db, "//:user1.bzl", user1_src);
        let user2_id = fixture.add_file(&mut analysis.db, "//:user2.bzl", user2_src);
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let edits = analysis
            .snapshot()
            .rename(pos, "new_fn")
            .unwrap()
            .unwrap()
            .unwrap();

        let defs_edits = &edits.iter().find(|(id, _)| *id == defs_id).unwrap().1;
        let user1_edits = &edits.iter().find(|(id, _)| *id == user1_id).unwrap().1;
        let user2_edits = &edits.iter().find(|(id, _)| *id == user2_id).unwrap().1;

        assert_eq!(
            apply_edits(defs_src, defs_edits),
            "def new_fn():\n    pass\n"
        );
        assert_eq!(
            apply_edits(user1_src, user1_edits),
            "load(\"//:defs.bzl\", \"new_fn\")\nnew_fn()\n"
        );
        assert_eq!(
            apply_edits(user2_src, user2_edits),
            "load(\"//:defs.bzl\", my_alias = \"new_fn\")\nmy_alias()\n"
        );
    }

    #[test]
    fn test_rename_rejects_keyword_and_invalid_ident() {
        let (analysis, fixture) = Analysis::from_single_file_fixture("x$0 = 1\n");
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        assert!(analysis.snapshot().rename(pos, "def").unwrap().is_err());
        assert!(analysis.snapshot().rename(pos, "123abc").unwrap().is_err());
        assert!(analysis.snapshot().rename(pos, "").unwrap().is_err());
    }

    #[test]
    fn test_prepare_rename_rejects_builtin() {
        let (analysis, fixture) = Analysis::from_single_file_fixture("l$0en([1, 2])\n");
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        assert!(analysis.snapshot().prepare_rename(pos).unwrap().is_none());
    }

    #[test]
    fn test_rename_build_target_cross_file() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let lib_src = "rust_library(name = \"lib\")\n";
        let app_src = "rust_binary(name = \"app\", deps = [\"//lib\", \"//lib:lib\"])\n";
        let lib_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//lib:BUILD.bazel",
            "rust_library(name = \"l$0ib\")\n",
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        let app_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//app:BUILD.bazel",
            app_src,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let edits = analysis
            .snapshot()
            .rename(pos, "core_lib")
            .unwrap()
            .unwrap()
            .unwrap();
        let lib_edits = &edits.iter().find(|(id, _)| *id == lib_id).unwrap().1;
        let app_edits = &edits.iter().find(|(id, _)| *id == app_id).unwrap().1;
        assert_eq!(
            apply_edits(lib_src, lib_edits),
            "rust_library(name = \"core_lib\")\n"
        );
        assert_eq!(
            apply_edits(app_src, app_edits),
            "rust_binary(name = \"app\", deps = [\"//lib:core_lib\", \"//lib:core_lib\"])\n"
        );
    }

    fn build_fixture(src: &str) -> (Analysis, FilePosition) {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            src,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        (analysis, FilePosition { file_id, pos })
    }

    #[test]
    fn rename_only_label_arguments_using_raw_string_spans() {
        let src = r#"# café :lib
filegroup(name = "l$0\x69b")
filegroup(name = "user", srcs = [":\x6cib", r':lib', '''//pkg:lib''', "lib"], tags = [":lib"])
"#;
        let (analysis, pos) = build_fixture(src);
        let snap = analysis.snapshot();
        let (range, name) = snap.prepare_rename(pos).unwrap().unwrap();
        let source = src.replace("$0", "");
        assert_eq!(name, "lib");
        assert_eq!(&source[std::ops::Range::<usize>::from(range)], r"l\x69b");
        let edits = snap.rename(pos, "renamed").unwrap().unwrap().unwrap();
        let rewritten = apply_edits(&source, &edits[0].1);
        assert_eq!(
            rewritten,
            r#"# café :lib
filegroup(name = "renamed")
filegroup(name = "user", srcs = [":renamed", r':renamed', '''//pkg:renamed''', "renamed"], tags = [":lib"])
"#
        );
        pesto_syntax::parse_module(&rewritten, &mut |err| panic!("{err:?}"));

        // Construct the inverse edits using byte offsets in the rewritten source.
        let mut inverse = Vec::new();
        let mut delta = 0isize;
        for edit in &edits[0].1 {
            let old = std::ops::Range::<usize>::from(edit.range);
            let start = old.start.checked_add_signed(delta).unwrap();
            let end = start + edit.new_text.len();
            delta = end as isize - old.end as isize;
            inverse.push(crate::TextEdit {
                range: pesto_syntax::TextRange::new((start as u32).into(), (end as u32).into()),
                new_text: source[old].to_string(),
            });
        }
        assert_eq!(apply_edits(&rewritten, &inverse), source);
    }

    #[test]
    fn rename_rejects_non_labels_conflicts_and_unresolved_references() {
        let (analysis, pos) = build_fixture("filegroup(name='lib', tags=[':l$0ib'])\n");
        assert!(analysis.snapshot().prepare_rename(pos).unwrap().is_none());
        for extra in [
            "filegroup(name='other')",
            "filegroup(name='lib')",
            "custom_rule(name='x', mystery=[':lib'])",
            "custom_rule(name='x', data=[':lib'])",
            "filegroup(name='x', tags=select({':lib': ['tag']}))",
            "filegroup(name='x', srcs=['@@//pkg:lib'])",
            "filegroup(name='x', srcs=['@//pkg:lib'])",
            "py_binary(name='x', data=[':lib'], args=['$(rootpath :lib)'])",
            "genrule(name='x', tools=[':lib'], cmd='cp $(location //pkg:lib) $@')",
            "filegroup(name='x', srcs=[':lib' + suffix])",
        ] {
            let (analysis, pos) = build_fixture(&format!("filegroup(name='l$0ib')\n{extra}\n"));
            assert!(
                analysis.snapshot().rename(pos, "other").unwrap().is_err(),
                "{extra}"
            );
        }
        let (analysis, pos) = build_fixture("filegroup(name='l$0ib')\n");
        assert!(
            analysis
                .snapshot()
                .rename(pos, r"bad\name")
                .unwrap()
                .is_err()
        );
    }
    #[test]
    fn rename_uses_custom_rule_attribute_types() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        analysis.set_builtin_defs(
            pesto_test_util::make_test_builtins(
                vec!["rule"],
                vec![("attr", "attr")],
                vec![pesto_test_util::FixtureType::new(
                    "attr",
                    vec![],
                    vec!["string_list", "label_list"],
                )],
            ),
            pesto_bazel::Builtins::default(),
        );
        fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            r#"
def _impl(ctx):
    pass
custom = rule(implementation = _impl, attrs = {
    "data": attr.string_list(),
    "inputs": attr.label_list(),
})
"#,
        );
        let source = r#"load("//:defs.bzl", "custom")
filegroup(name = "l$0ib")
custom(name = "use", data = [":lib"], inputs = [":lib"])
"#;
        fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            source,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let edits = analysis
            .snapshot()
            .rename(FilePosition { file_id, pos }, "core")
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            apply_edits(&source.replace("$0", ""), &edits[0].1),
            r#"load("//:defs.bzl", "custom")
filegroup(name = "core")
custom(name = "use", data = [":lib"], inputs = [":core"])
"#
        );
    }
}
