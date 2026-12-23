use std::path::PathBuf;

use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::ResolvedPath;
use pesto_common::parse;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;

use crate::Database;
use crate::FilePosition;
use crate::build_targets;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentLinkTarget {
    Path(PathBuf),
    FileId(FileId),
    Position(FilePosition),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentLink {
    pub range: TextRange,
    pub target: DocumentLinkTarget,
    pub tooltip: Option<String>,
}

fn is_bazel_label(s: &str) -> bool {
    s.starts_with("//") || s.starts_with(':') || s.starts_with('@')
}

pub(crate) fn document_links(db: &Database, file_id: FileId) -> Option<Vec<DocumentLink>> {
    let file = db.get_file(file_id)?;
    match file.api_context(db) {
        pesto_bazel::APIContext::Bazelrc => return crate::bazelrc::document_links(db, file_id),
        pesto_bazel::APIContext::Bazeliskrc => {
            return crate::bazeliskrc::document_links(db, file_id);
        }
        _ => {}
    }
    let parse = parse(db, file);
    let root = parse.syntax(db);
    let mut links = Vec::new();

    let resolve = |value: &str| {
        Some(match db.resolve_path(value, file_id).ok()?? {
            ResolvedPath::Source { path } => DocumentLinkTarget::Path(path),
            ResolvedPath::BuildTarget { build_file, .. } => DocumentLinkTarget::FileId(build_file),
        })
    };

    for node in root.descendants() {
        let (token, lit) = if let Some(load) = ast::LoadModule::cast(node.clone())
            && let Some(token) = load.name().and_then(ast::String::cast)
        {
            (token, None)
        } else if let Some(lit) = ast::LiteralExpr::cast(node)
            && let ast::LiteralKind::String(token) = lit.kind()
        {
            (token, Some(lit))
        } else {
            continue;
        };
        let Some((value, range)) = token.value_and_range() else {
            continue;
        };
        let arg = lit.as_ref().and_then(crate::bzlmod::ModuleArgument::of);
        let (target, tooltip) = if let Some(label) =
            arg.as_ref().and_then(|a| a.module_label(&value))
        {
            (resolve(&label), label)
        } else if let Some(lit) = lit {
            if !is_bazel_label(&value) && !arg.is_some_and(|a| a.is_path()) {
                continue;
            }
            let target = match build_targets::destination(db, file, &lit, &value) {
                Some(build_targets::Destination::Rule {
                    file_id,
                    name_range,
                    ..
                }) => DocumentLinkTarget::Position(FilePosition {
                    file_id,
                    pos: name_range.start(),
                }),
                Some(build_targets::Destination::Source(path)) => DocumentLinkTarget::Path(path),
                None => continue,
            };
            (Some(target), value.into_string())
        } else {
            (resolve(&value), value.into_string())
        };
        if let Some(target) = target {
            links.push(DocumentLink {
                range,
                target,
                tooltip: Some(tooltip),
            });
        }
    }

    Some(links)
}

#[cfg(test)]
mod tests {
    use pesto_hir::Fixture;

    use crate::Analysis;
    use crate::document_links::DocumentLinkTarget;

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
    fn module_name_links_share_definition_destinations() {
        use crate::FilePosition;
        use crate::LocationLink;
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let repo = "@chosen//:MODULE.bazel";
        let target = fixture.add_file(&mut analysis.db, repo, "module(name='chosen')\n");
        let src = "bazel_dep(name='original', repo_name='chosen', version='1.0')\n\
                   single_version_override(module_name='chosen', version='2.0')\n";
        let file_id = fixture.add_file(&mut analysis.db, "MODULE.bazel", src);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let snapshot = analysis.snapshot();
        let links = snapshot.document_links(file_id).unwrap().unwrap();
        assert_eq!(links.len(), 2, "{links:?}");
        for (link, name) in links.iter().zip(["original", "chosen"]) {
            assert_eq!(&src[link.range], name);
            assert_eq!(link.tooltip.as_deref(), Some(repo));
            let pos = FilePosition {
                file_id,
                pos: link.range.start(),
            };
            let defs = snapshot.goto_definition(pos, false).unwrap().unwrap();
            assert!(
                matches!(defs.as_slice(), [LocationLink::Local {target_file_id, ..}] if *target_file_id == target)
            );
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
