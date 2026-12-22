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
            .all(|c| c.is_ascii_graphic() && !matches!(c, '/' | ':' | '"' | '\''))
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

        return Ok(Some(by_file.into_iter().collect()));
    }

    if let Some((pkg, name, _)) = build_targets::target_at_position(db, pos) {
        if !is_valid_bazel_target_name(new_name) {
            return Err(format!("\"{new_name}\" is not a valid Bazel target name"));
        }
        let refs = build_targets::find_target_references(db, &pkg, &name);
        let mut by_file: BTreeMap<FileId, Vec<TextEdit>> = BTreeMap::new();
        for r in refs {
            let new_text = match r.kind {
                build_targets::TargetRefKind::DeclarationName => new_name.to_string(),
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
        return Ok(Some(by_file.into_iter().collect()));
    }

    if !is_valid_starlark_ident(new_name) {
        return Err(format!("\"{new_name}\" is not a valid Starlark identifier"));
    }
    Ok(None)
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
}
