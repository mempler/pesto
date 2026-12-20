use std::path::PathBuf;

use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_common::ResolvedPath;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::Database;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentLinkTarget {
    Path(PathBuf),
    FileId(FileId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentLink {
    pub range: TextRange,
    pub target: DocumentLinkTarget,
    pub tooltip: Option<String>,
}

fn inner_string_range(tok: &ast::String, value: &str, offset: u32) -> TextRange {
    let start = tok.syntax().text_range().start() + TextSize::from(offset);
    let end = start + TextSize::from(value.len() as u32);
    TextRange::new(start, end)
}

fn is_first_arg_of_path_call(lit: &ast::LiteralExpr) -> bool {
    let Some(simple) = lit.syntax().parent().and_then(ast::SimpleArgument::cast) else {
        return false;
    };
    let Some(args) = simple.syntax().parent().and_then(ast::Arguments::cast) else {
        return false;
    };
    let Some(first_arg) = args.arguments().next() else {
        return false;
    };
    if first_arg.syntax() != simple.syntax() {
        return false;
    }
    let Some(call) = args.syntax().parent().and_then(ast::CallExpr::cast) else {
        return false;
    };
    let Some(ast::Expression::Name(name_ref)) = call.callee() else {
        return false;
    };
    matches!(
        name_ref.name().as_ref().map(|t| t.text()),
        Some("include" | "use_extension" | "use_repo_rule")
    )
}

fn bazel_dep_repo_label(lit: &ast::LiteralExpr) -> Option<String> {
    let arg_node = lit.syntax().parent()?;
    let args = arg_node
        .parent()
        .and_then(ast::Arguments::cast)
        .or_else(|| ast::Arguments::cast(arg_node))?;
    let call = args.syntax().parent().and_then(ast::CallExpr::cast)?;
    let ast::Expression::Name(name_ref) = call.callee()? else {
        return None;
    };
    if name_ref.name()?.text() != "bazel_dep" {
        return None;
    }

    let mut dep_name = None;
    let mut repo_name = None;
    let mut is_name_arg = false;
    let mut positional_idx = 0usize;
    for arg in args.arguments() {
        match arg {
            ast::Argument::Simple(simple) => {
                if positional_idx == 0 {
                    if let Some(ast::Expression::Literal(l)) = simple.expr() {
                        if let ast::LiteralKind::String(s) = l.kind() {
                            dep_name = s.value();
                        }
                        if l.syntax() == lit.syntax() {
                            is_name_arg = true;
                        }
                    }
                }
                positional_idx += 1;
            }
            ast::Argument::Keyword(kw) => {
                let kw_name = kw.name()?.name()?;
                if let Some(ast::Expression::Literal(l)) = kw.expr() {
                    if let ast::LiteralKind::String(s) = l.kind() {
                        if kw_name.text() == "name" {
                            dep_name = s.value();
                            if l.syntax() == lit.syntax() {
                                is_name_arg = true;
                            }
                        } else if kw_name.text() == "repo_name" {
                            repo_name = s.value();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !is_name_arg {
        return None;
    }
    let repo = repo_name.or(dep_name)?;
    Some(format!("@{}//:MODULE.bazel", repo))
}

fn is_bazel_label(s: &str) -> bool {
    s.starts_with("//") || s.starts_with(':') || s.starts_with('@')
}

pub(crate) fn document_links(db: &Database, file_id: FileId) -> Option<Vec<DocumentLink>> {
    let file = db.get_file(file_id)?;
    let dialect = file.dialect(db);
    let parse = parse(db, file);
    let root = parse.syntax(db);
    let mut links = Vec::new();

    let try_make_link = |str_tok: &ast::String, force: bool| -> Option<DocumentLink> {
        let (value, offset) = str_tok.value_and_offset()?;
        if !force && !is_bazel_label(&value) {
            return None;
        }
        let resolved = db.resolve_path(&value, dialect, file_id).ok()??;
        let target = match resolved {
            ResolvedPath::Source { path } => DocumentLinkTarget::Path(path),
            ResolvedPath::BuildTarget { build_file, .. } => DocumentLinkTarget::FileId(build_file),
        };
        Some(DocumentLink {
            range: inner_string_range(str_tok, &value, offset),
            target,
            tooltip: Some(value.to_string()),
        })
    };

    for node in root.descendants() {
        if let Some(load_module) = ast::LoadModule::cast(node.clone()) {
            if let Some(name_tok) = load_module.name().and_then(ast::String::cast) {
                if let Some(link) = try_make_link(&name_tok, true) {
                    links.push(link);
                }
            }
        } else if let Some(lit) = ast::LiteralExpr::cast(node) {
            if let ast::LiteralKind::String(str_tok) = lit.kind() {
                if let Some(label) = bazel_dep_repo_label(&lit) {
                    if let Ok(Some(resolved)) = db.resolve_path(&label, dialect, file_id) {
                        if let Some((value, offset)) = str_tok.value_and_offset() {
                            let target = match resolved {
                                ResolvedPath::Source { path } => DocumentLinkTarget::Path(path),
                                ResolvedPath::BuildTarget { build_file, .. } => {
                                    DocumentLinkTarget::FileId(build_file)
                                }
                            };
                            links.push(DocumentLink {
                                range: inner_string_range(&str_tok, &value, offset),
                                target,
                                tooltip: Some(label),
                            });
                            continue;
                        }
                    }
                }
                let is_call_path = is_first_arg_of_path_call(&lit);
                if let Some(link) = try_make_link(&str_tok, is_call_path) {
                    links.push(link);
                }
            }
        }
    }

    Some(links)
}

#[cfg(test)]
mod tests {
    use starpls_hir::Fixture;

    use crate::document_links::DocumentLinkTarget;
    use crate::Analysis;

    #[test]
    fn test_document_links_load_and_label() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(&mut analysis.db, "//:defs.bzl", "x = 1\n");
        let main_id = fixture.add_file(
            &mut analysis.db,
            "//:BUILD.bazel",
            r#"
load("//:defs.bzl", "x")
foo = "//:defs.bzl"
plain = "not_a_label"
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let links = analysis
            .snapshot()
            .document_links(main_id)
            .unwrap()
            .unwrap();
        assert_eq!(links.len(), 2);
        for link in links {
            assert_eq!(link.tooltip.as_deref(), Some("//:defs.bzl"));
            assert!(matches!(link.target, DocumentLinkTarget::Path(_)));
        }
    }

    #[test]
    fn test_document_links_bazel_dep() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "@foo//:MODULE.bazel",
            "module(name = \"foo\")\n",
        );
        let mod_id = fixture.add_file(
            &mut analysis.db,
            "MODULE.bazel",
            "bazel_dep(name = \"foo\", version = \"1.0\")\n",
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let links = analysis.snapshot().document_links(mod_id).unwrap().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].tooltip.as_deref(), Some("@foo//:MODULE.bazel"));
    }
}
