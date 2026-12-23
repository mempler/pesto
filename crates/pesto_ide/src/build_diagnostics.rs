use std::collections::HashSet;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::Diagnostic;
use pesto_common::DiagnosticTag;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::FileRange;
use pesto_common::Severity;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;

use crate::Database;
use crate::build_targets;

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
    if file.info(db)
        != (FileInfo {
            api_context: APIContext::Build,
            is_external: false,
        })
    {
        return Vec::new();
    }

    let mut diags = Vec::new();
    let mut visibility_inputs = rustc_hash::FxHashSet::default();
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
                        message: format!("Duplicate entry \"{value}\" in \"{attr_name}\""),
                        severity: Severity::Warning,
                        range: FileRange {
                            file_id,
                            range: elem_range,
                        },
                        tags: Some(vec![DiagnosticTag::Unnecessary]),
                    });
                }

                if !check_vis {
                    continue;
                }
                let Some((target_pkg, target_name)) =
                    build_targets::parse_workspace_label(&value, &current_pkg)
                else {
                    continue;
                };
                if target_pkg == current_pkg {
                    continue;
                }
                visibility_inputs.insert(target_pkg.clone());
                if let Some((_, vis)) =
                    build_targets::find_target_in_workspace(db, file_id, &target_pkg, &target_name)
                    && let Some(labels) = vis.labels()
                    && !build_targets::is_visible_to(&target_pkg, labels, &current_pkg)
                {
                    diags.push(Diagnostic {
                                        message: format!(
                                            "Target \"//{target_pkg}:{target_name}\" is not visible from package \"//{current_pkg}\""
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

    db.workspace_index
        .checked_visibility(file_id, visibility_inputs);
    diags
}

#[cfg(test)]
mod tests {
    use pesto_bazel::APIContext;
    use pesto_common::FileInfo;
    use pesto_hir::Fixture;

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
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(build_id).unwrap();
        assert!(
            diags
                .iter()
                .any(|d| d.message == "Duplicate target name \"dup\"")
        );
        assert!(
            diags
                .iter()
                .any(|d| d.message == "Duplicate entry \":dup\" in \"deps\"")
        );
    }

    #[test]
    fn test_visibility_diagnostics() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//secret:BUILD.bazel",
            r#"
package(default_visibility = TEAM)
rust_library(name = "priv", visibility = ["//visibility:private"])
rust_library(name = "pub", visibility = ["//visibility:public"])
rust_library(name = "computed", visibility = TEAM)
rust_library(name = "inherited")
exports_files(["asset"], visibility = TEAM)
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        let app_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//app:BUILD.bazel",
            r#"
rust_binary(
    name = "app",
    deps = ["//secret:priv", "//secret:pub", "//secret:computed", "//secret:inherited", "//secret:asset"],
)
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(app_id).unwrap();
        assert!(diags.iter().any(|d| {
            d.message == "Target \"//secret:priv\" is not visible from package \"//app\""
        }));
        assert!(!diags.iter().any(|d| d.message.contains("//secret:pub")));
        for name in ["computed", "inherited", "asset"] {
            assert!(
                !diags
                    .iter()
                    .any(|d| d.message.contains(&format!("//secret:{name}"))),
                "unknown visibility of {name} must not be reported as private"
            );
        }
    }
}
