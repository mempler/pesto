use std::collections::BTreeMap;

use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::completions::TextEdit;
use crate::Database;
use crate::FileEdits;

fn split_label(label: &str) -> Option<(&str, &str)> {
    label.strip_prefix("//")?.split_once(':')
}

fn inner_string_range(tok: &ast::String, value: &str, offset: u32) -> TextRange {
    let start = tok.syntax().text_range().start() + TextSize::from(offset);
    let end = start + TextSize::from(value.len() as u32);
    TextRange::new(start, end)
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
        {
            if cur_pkg == old_pkg && raw == format!(":{}", old_target) {
                return Some(if new_pkg == cur_pkg {
                    format!(":{}", new_target)
                } else {
                    new_label.clone()
                });
            }
        }
    }
    None
}

fn is_first_arg_of_bzl_load_call(lit: &ast::LiteralExpr) -> bool {
    let Some(simple) = lit.syntax().parent().and_then(ast::SimpleArgument::cast) else {
        return false;
    };
    let Some(args) = simple.syntax().parent().and_then(ast::Arguments::cast) else {
        return false;
    };
    let Some(first) = args.arguments().next() else {
        return false;
    };
    if first.syntax() != simple.syntax() {
        return false;
    }
    let Some(call) = args.syntax().parent().and_then(ast::CallExpr::cast) else {
        return false;
    };
    let Some(ast::Expression::Name(callee)) = call.callee() else {
        return false;
    };
    matches!(
        callee.name().as_ref().map(|t| t.text()),
        Some("use_extension" | "use_repo_rule" | "include")
    )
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
        if matches!(
            file.info(db),
            Some(FileInfo::Bazel {
                is_external: true,
                ..
            })
        ) {
            continue;
        }
        let current_pkg = db.resolve_file_label(fid).and_then(|label| {
            let (pkg, _) = split_label(&label)?;
            Some(pkg.to_string())
        });
        let root = parse(db, file).syntax(db);
        for node in root.descendants() {
            let str_tok = if let Some(load_mod) = ast::LoadModule::cast(node.clone()) {
                load_mod.name().and_then(ast::String::cast)
            } else if let Some(lit) = ast::LiteralExpr::cast(node) {
                if is_first_arg_of_bzl_load_call(&lit) {
                    match lit.kind() {
                        ast::LiteralKind::String(s) => Some(s),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let Some(str_tok) = str_tok else {
                continue;
            };
            let Some((value, offset)) = str_tok.value_and_offset() else {
                continue;
            };
            let Some(new_label) = rewrite_label(&value, current_pkg.as_deref(), renames) else {
                continue;
            };
            let range = inner_string_range(&str_tok, &value, offset);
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
    use starpls_hir::Fixture;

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
