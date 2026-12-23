use std::collections::BTreeMap;

use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;

use crate::Database;
use crate::FileEdits;
use crate::completions::TextEdit;

fn split_label(label: &str) -> Option<(&str, &str)> {
    label.strip_prefix("//")?.split_once(':')
}

fn rewrite_label(
    raw: &str,
    current_pkg: Option<&str>,
    renames: &[(String, String)],
) -> Option<String> {
    for (old_label, new_label) in renames {
        if raw == old_label {
            return Some(new_label.clone());
        }
        if let (Some(cur_pkg), Some((old_pkg, old_target)), Some((new_pkg, new_target))) =
            (current_pkg, split_label(old_label), split_label(new_label))
            && cur_pkg == old_pkg
            && raw == format!(":{old_target}")
        {
            return Some(if new_pkg == cur_pkg {
                format!(":{new_target}")
            } else {
                new_label.clone()
            });
        }
    }
    None
}

pub(crate) fn will_rename_files(db: &Database, renames: &[(String, String)]) -> FileEdits {
    if renames.is_empty() {
        return Vec::new();
    }
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    let mut by_file: BTreeMap<FileId, Vec<TextEdit>> = BTreeMap::new();

    for fid in file_ids {
        let Some(file) = db.get_file(fid) else {
            continue;
        };
        if file.is_external(db) || !file.api_context(db).is_starlark() {
            continue;
        }
        let current_pkg = db.resolve_file_label(fid).and_then(|label| {
            let (pkg, _) = split_label(&label)?;
            Some(pkg.to_string())
        });
        let module = file.api_context(db) == pesto_bazel::APIContext::Module;
        let root = parse(db, file).syntax(db);
        for node in root.descendants() {
            let token = if let Some(load) = ast::LoadModule::cast(node.clone())
                && let Some(token) = load.name().and_then(ast::String::cast)
            {
                token
            } else if module
                && let Some(lit) = ast::LiteralExpr::cast(node)
                && let ast::LiteralKind::String(token) = lit.kind()
                && crate::bzlmod::ModuleArgument::of(&lit).is_some_and(|a| a.is_path())
            {
                token
            } else {
                continue;
            };
            let Some((value, range)) = token.value_and_range() else {
                continue;
            };
            let Some(new_label) = rewrite_label(&value, current_pkg.as_deref(), renames) else {
                continue;
            };
            let edits = by_file.entry(fid).or_default();
            if !edits.iter().any(|e| e.range == range) {
                edits.push(TextEdit {
                    range,
                    new_text: new_label,
                });
            }
        }
    }

    by_file.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use pesto_hir::Fixture;

    use crate::Analysis;

    fn apply_edits(source: &str, edits: &[crate::TextEdit]) -> String {
        let mut out = source.to_string();
        let mut sorted = edits.to_vec();
        sorted.sort_by_key(|a| std::cmp::Reverse(a.range.start()));
        for edit in sorted {
            let s: usize = edit.range.start().into();
            let e: usize = edit.range.end().into();
            out.replace_range(s..e, &edit.new_text);
        }
        out
    }

    #[test]
    fn file_move_preserves_delimiters_and_only_rewrites_module_paths() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let load = r#"load(":o\x6cd.bzl", "symbol")"#;
        let id = fixture.add_file(&mut analysis.db, "//pkg:defs.bzl", load);
        let src = r#"include(r':old.bzl')
use_extension(''':old.bzl''', ':old.bzl')
use_repo_rule(':old.bzl', 'rule')
unrelated(":old.bzl")
"#;
        let module = fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:tools.MODULE.bazel",
            src,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let edits = analysis
            .snapshot()
            .will_rename_files(vec![("//pkg:old.bzl".into(), "//pkg:new.bzl".into())])
            .unwrap();
        assert_eq!(edits.len(), 2);
        let for_file = |file| &edits.iter().find(|(fid, _)| *fid == file).unwrap().1;
        assert_eq!(
            apply_edits(load, for_file(id)),
            r#"load(":new.bzl", "symbol")"#
        );
        assert_eq!(
            apply_edits(src, for_file(module)),
            r#"include(r':new.bzl')
use_extension(''':new.bzl''', ':old.bzl')
use_repo_rule(':new.bzl', 'rule')
unrelated(":old.bzl")
"#
        );
    }

    #[test]
    fn file_moves_leave_arguments_of_local_functions_alone() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//pkg:defs.bzl",
            "def include(label):\n    return label\n\nx = include(label='//pkg:old.bzl')\ny = include(':old.bzl')\n",
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let edits = analysis
            .snapshot()
            .will_rename_files(vec![("//pkg:old.bzl".into(), "//pkg:new.bzl".into())])
            .unwrap();
        assert!(edits.is_empty());
    }

    #[test]
    fn module_file_moves_recognize_keyword_paths_and_ignore_symbol_names() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let src = "include(label='//pkg:old.bzl')\n\
                   use_extension(extension_bzl_file='//pkg:old.bzl', extension_name='//pkg:old.bzl')\n\
                   use_repo_rule(repo_rule_name='//pkg:old.bzl', repo_rule_bzl_file='//pkg:old.bzl')\n\
                   other(label='//pkg:old.bzl')\n";
        let id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            src,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let edits = analysis
            .snapshot()
            .will_rename_files(vec![("//pkg:old.bzl".into(), "//pkg:new.bzl".into())])
            .unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].0, id);
        assert_eq!(
            apply_edits(src, &edits[0].1),
            "include(label='//pkg:new.bzl')\n\
             use_extension(extension_bzl_file='//pkg:new.bzl', extension_name='//pkg:old.bzl')\n\
             use_repo_rule(repo_rule_name='//pkg:old.bzl', repo_rule_bzl_file='//pkg:new.bzl')\n\
             other(label='//pkg:old.bzl')\n"
        );
    }

    #[test]
    fn test_will_rename_files_updates_loads() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let same_pkg_src = "load(\":old.bzl\", \"x\")\n";
        let other_pkg_src = "load(\"//pkg:old.bzl\", \"x\")\n";
        fixture.add_file(&mut analysis.db, "//pkg:old.bzl", "x = 1\n");
        let same_id = fixture.add_file(&mut analysis.db, "//pkg:a.bzl", same_pkg_src);
        let other_id = fixture.add_file(&mut analysis.db, "//other:b.bzl", other_pkg_src);
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let edits = analysis
            .snapshot()
            .will_rename_files(vec![(
                "//pkg:old.bzl".to_string(),
                "//new_pkg:new.bzl".to_string(),
            )])
            .unwrap();
        let same_edits = &edits.iter().find(|(id, _)| *id == same_id).unwrap().1;
        let other_edits = &edits.iter().find(|(id, _)| *id == other_id).unwrap().1;
        assert_eq!(
            apply_edits(same_pkg_src, same_edits),
            "load(\"//new_pkg:new.bzl\", \"x\")\n"
        );
        assert_eq!(
            apply_edits(other_pkg_src, other_edits),
            "load(\"//new_pkg:new.bzl\", \"x\")\n"
        );
    }
}
