use std::collections::HashSet;

use starpls_bazel::APIContext;
use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::Diagnostic;
use starpls_common::DiagnosticTag;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_common::FileRange;
use starpls_common::Severity;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};

use crate::build_targets;
use crate::Database;

const DEDUP_ATTRS: &[&str] = &[
    "deps",
    "srcs",
    "visibility",
    "data",
    "hdrs",
    "exports",
    "runtime_deps",
];

const VISIBILITY_CHECK_ATTRS: &[&str] =
    &["deps", "srcs", "data", "tools", "exports", "runtime_deps"];

pub(crate) fn build_diagnostics(db: &Database, file_id: FileId) -> Vec<Diagnostic> {
    let Some(file) = db.get_file(file_id) else {
        return Vec::new();
    };
    if !matches!(
        file.info(db),
        Some(FileInfo::Bazel {
            api_context: APIContext::Build,
            is_external: false,
        })
    ) {
        return Vec::new();
    }

    let mut diags = Vec::new();
    let current_pkg = db.resolve_build_file(file_id).unwrap_or_default();

    // 1. Duplicate target names.
    if let Some(bf) = build_targets::targets_in_build_file(db, file_id) {
        let mut seen_names = HashSet::new();
        for target in &bf.targets {
            if target.rule_kind == "exports_files" {
                continue;
            }
            if !seen_names.insert(target.name.clone()) {
                diags.push(Diagnostic {
                    message: format!("Duplicate target name \"{}\"", target.name),
                    severity: Severity::Error,
                    range: FileRange {
                        file_id,
                        range: target.name_literal_range,
                    },
                    tags: None,
                });
            }
        }
    }

    // 2. Duplicate list entries & visibility violations.
    let root = parse(db, file).syntax(db);
    let Some(module) = ast::Module::cast(root) else {
        return diags;
    };

    for stmt in module.statements() {
        let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
            continue;
        };
        let Some(args) = call.arguments() else {
            continue;
        };
        for arg in args.arguments() {
            let ast::Argument::Keyword(kw) = arg else {
                continue;
            };
            let Some(attr_name_tok) = kw.name().and_then(|n| n.name()) else {
                continue;
            };
            let attr_name = attr_name_tok.text();
            let check_dedup = DEDUP_ATTRS.contains(&attr_name);
            let check_vis = VISIBILITY_CHECK_ATTRS.contains(&attr_name);
            if !check_dedup && !check_vis {
                continue;
            }
            let Some(ast::Expression::List(list)) = kw.expr() else {
                continue;
            };

            let mut seen_entries = HashSet::new();
            for elem in list.elements() {
                let ast::Expression::Literal(lit) = elem else {
                    continue;
                };
                let ast::LiteralKind::String(str_tok) = lit.kind() else {
                    continue;
                };
                let Some(value) = str_tok.value() else {
                    continue;
                };
                let elem_range = str_tok.syntax().text_range();

                if check_dedup && !seen_entries.insert(value.to_string()) {
                    diags.push(Diagnostic {
                        message: format!("Duplicate entry \"{}\" in \"{}\"", value, attr_name),
                        severity: Severity::Warning,
                        range: FileRange {
                            file_id,
                            range: elem_range,
                        },
                        tags: Some(vec![DiagnosticTag::Unnecessary]),
                    });
                }

                if check_vis {
                    if let Some((target_pkg, target_name)) =
                        build_targets::parse_workspace_label(&value, &current_pkg)
                    {
                        if target_pkg != current_pkg {
                            if let Some((_, vis)) = build_targets::find_target_in_workspace(
                                db,
                                &target_pkg,
                                &target_name,
                            ) {
                                if !build_targets::is_visible_to(&target_pkg, &vis, &current_pkg) {
                                    diags.push(Diagnostic {
                                        message: format!(
                                            "Target \"//{}:{}\" is not visible from package \"//{}\"",
                                            target_pkg, target_name, current_pkg
                                        ),
                                        severity: Severity::Warning,
                                        range: FileRange {
                                            file_id,
                                            range: elem_range,
                                        },
                                        tags: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    diags
}

#[cfg(test)]
mod tests {
    use starpls_bazel::APIContext;
    use starpls_common::Dialect;
    use starpls_common::FileInfo;
    use starpls_hir::Fixture;

    use crate::Analysis;

    #[test]
    fn test_duplicate_target_name_and_duplicate_dep() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let build_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            r#"
rust_library(name = "dup")
rust_library(name = "dup")
rust_binary(
    name = "bin",
    deps = [":dup", ":dup"],
)
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(build_id).unwrap();
        assert!(diags
            .iter()
            .any(|d| d.message == "Duplicate target name \"dup\""));
        assert!(diags
            .iter()
            .any(|d| d.message == "Duplicate entry \":dup\" in \"deps\""));
    }

    #[test]
    fn test_visibility_diagnostics() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//secret:BUILD.bazel",
            r#"
rust_library(name = "priv", visibility = ["//visibility:private"])
rust_library(name = "pub", visibility = ["//visibility:public"])
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            }),
        );
        let app_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//app:BUILD.bazel",
            r#"
rust_binary(
    name = "app",
    deps = ["//secret:priv", "//secret:pub"],
)
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Build,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(app_id).unwrap();
        assert!(diags.iter().any(|d| {
            d.message == "Target \"//secret:priv\" is not visible from package \"//app\""
        }));
        assert!(!diags.iter().any(|d| d.message.contains("//secret:pub")));
    }
}
