use starpls_bazel::APIContext;
use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;

use crate::build_targets;
use crate::Database;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeLens {
    pub range: TextRange,
    pub title: String,
    pub command: String,
    pub arguments: Vec<String>,
}

pub(crate) fn code_lens(db: &Database, file_id: FileId) -> Option<Vec<CodeLens>> {
    let file = db.get_file(file_id)?;
    if !matches!(
        file.info(db),
        Some(FileInfo::Bazel {
            api_context: APIContext::Build,
            is_external: false,
        })
    ) {
        return Some(Vec::new());
    }

    let package = db.resolve_build_file(file_id).unwrap_or_default();
    let root = parse(db, file).syntax(db);
    let module = ast::Module::cast(root)?;
    let mut lenses = Vec::new();

    for stmt in module.statements() {
        let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
            continue;
        };
        let Some(ast::Expression::Name(callee)) = call.callee() else {
            continue;
        };
        let Some(rule_name_tok) = callee.name() else {
            continue;
        };
        let rule_name = rule_name_tok.text();
        let Some(args) = call.arguments() else {
            continue;
        };
        let target_name = args.arguments().find_map(|arg| {
            let ast::Argument::Keyword(kw) = arg else {
                return None;
            };
            if kw.name()?.name()?.text() != "name" {
                return None;
            }
            let Some(ast::Expression::Literal(lit)) = kw.expr() else {
                return None;
            };
            match lit.kind() {
                ast::LiteralKind::String(s) => s.value().map(|v| v.to_string()),
                _ => None,
            }
        });
        let Some(target_name) = target_name else {
            continue;
        };
        let label = format!("//{}:{}", package, target_name);
        let range = callee.syntax().text_range();
        let ref_count = build_targets::find_target_references(db, &package, &target_name)
            .into_iter()
            .filter(|r| r.kind != build_targets::TargetRefKind::DeclarationName)
            .count();
        lenses.push(CodeLens {
            range,
            title: format!("Build {}", label),
            command: "starpls.bazelBuild".to_string(),
            arguments: vec![label.clone()],
        });
        if rule_name.ends_with("_test") || rule_name == "test_suite" {
            lenses.push(CodeLens {
                range,
                title: format!("Test {}", label),
                command: "starpls.bazelTest".to_string(),
                arguments: vec![label],
            });
        }
        if ref_count > 0 {
            lenses.push(CodeLens {
                range,
                title: if ref_count == 1 {
                    "1 reference".to_string()
                } else {
                    format!("{} references", ref_count)
                },
                command: String::new(),
                arguments: Vec::new(),
            });
        }
    }

    Some(lenses)
}

#[cfg(test)]
mod tests {
    use starpls_bazel::APIContext;
    use starpls_common::Dialect;
    use starpls_common::FileInfo;
    use starpls_hir::Fixture;

    use crate::Analysis;

    #[test]
    fn test_code_lens_build_and_test_targets() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let build_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            r#"
rust_library(name = "mylib")
rust_test(name = "mytest")
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let lenses = analysis.snapshot().code_lens(build_id).unwrap().unwrap();
        let titles: Vec<&str> = lenses.iter().map(|l| l.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Build //pkg:mylib",
                "Build //pkg:mytest",
                "Test //pkg:mytest",
            ]
        );
    }
}
