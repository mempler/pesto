use std::cmp::Ordering;

use pesto_bazel::bzlmod::compare_bzlmod_versions;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_hir::DisplayWithDb;
use pesto_hir::Semantics;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Database;
use crate::bzlmod;

const SKIP_BUILTINS: &[&str] = &[
    "len",
    "str",
    "int",
    "bool",
    "float",
    "repr",
    "type",
    "list",
    "tuple",
    "dict",
    "set",
    "depset",
    "select",
    "glob",
    "Label",
    "print",
    "fail",
    "hash",
    "range",
    "enumerate",
    "zip",
    "sorted",
    "reversed",
    "min",
    "max",
    "all",
    "any",
    "hasattr",
    "getattr",
    "dir",
    "include",
    "package_relative_label",
    "struct",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlayHintKind {
    Type,
    Parameter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlayHint {
    pub position: TextSize,
    pub label: String,
    pub kind: InlayHintKind,
    pub padding_left: bool,
    pub padding_right: bool,
}

fn expr_matches_param_name(expr: &ast::Expression, param_name: &str) -> bool {
    match expr {
        ast::Expression::Name(name_ref) => {
            name_ref.name().is_some_and(|tok| tok.text() == param_name)
        }
        ast::Expression::Dot(dot) => dot
            .field()
            .and_then(|n| n.name())
            .is_some_and(|tok| tok.text() == param_name),
        _ => false,
    }
}

pub(crate) fn inlay_hints(
    db: &Database,
    file_id: FileId,
    range: TextRange,
) -> Option<Vec<InlayHint>> {
    let file = db.get_file(file_id)?;
    if !file.api_context(db).is_starlark() {
        return None;
    }
    let sema = Semantics::new(db);
    let parse = sema.parse(file);
    let root = parse.syntax(db);
    let mut hints = Vec::new();

    if bzlmod::is_module_file(db, file_id) {
        let mut push_version_hint =
            |name: &str, declared: Option<&str>, anchor_range: TextRange| {
                if anchor_range.end() < range.start() || anchor_range.start() > range.end() {
                    return;
                }
                let meta = db.module_registry.module_metadata(name, false);
                let resolved = db.module_registry.resolved_version(name);
                let latest = meta
                    .as_ref()
                    .and_then(|m| m.latest_non_yanked_version())
                    .map(ToString::to_string);
                let label = match declared.filter(|v| !v.is_empty()) {
                    Some(ver) => {
                        if meta.as_ref().is_some_and(|m| m.yank_reason(ver).is_some()) {
                            "⚠ yanked".to_string()
                        } else if let Some(res) = resolved.as_ref().filter(|r| r.version != ver) {
                            if let Some(latest_ver) = latest.as_deref().filter(|l| {
                                compare_bzlmod_versions(l, &res.version) == Ordering::Greater
                            }) {
                                format!("→ resolved {} · ⬆ {latest_ver}", res.version)
                            } else {
                                format!("→ resolved {}", res.version)
                            }
                        } else if let Some(latest_ver) = latest.as_deref() {
                            match compare_bzlmod_versions(latest_ver, ver) {
                                Ordering::Greater => format!("⬆ {latest_ver}"),
                                Ordering::Equal => "✓ latest".to_string(),
                                Ordering::Less => return,
                            }
                        } else {
                            return;
                        }
                    }
                    None => {
                        if let Some(res) = resolved {
                            format!("→ resolved {}", res.version)
                        } else {
                            return;
                        }
                    }
                };
                hints.push(InlayHint {
                    position: anchor_range.end(),
                    label,
                    kind: InlayHintKind::Type,
                    padding_left: true,
                    padding_right: false,
                });
            };

        for dep in bzlmod::extract_bazel_deps(&root) {
            let anchor = dep.version_range.unwrap_or(dep.name_range);
            push_version_hint(&dep.name, dep.version.as_deref(), anchor);
        }
        for ov in bzlmod::extract_overrides(&root) {
            if ov.directive == "single_version_override"
                && let Some(ver_range) = ov.version_range
            {
                push_version_hint(&ov.module_name, ov.version.as_deref(), ver_range);
            }
        }
    }

    for node in root.descendants() {
        let node_range = node.text_range();
        if node_range.end() < range.start() || node_range.start() > range.end() {
            continue;
        }

        if let Some(call) = ast::CallExpr::cast(node.clone()) {
            let Some(callee) = call.callee() else {
                continue;
            };
            if let ast::Expression::Name(name_ref) = &callee
                && name_ref
                    .name()
                    .is_some_and(|tok| SKIP_BUILTINS.contains(&tok.text()))
            {
                continue;
            }
            let Some(args) = call.arguments() else {
                continue;
            };
            // Only a positional prefix can produce parameter labels. Find its
            // first visible argument before doing any type inference.
            let mut positional = args
                .arguments()
                .map_while(|arg| match arg {
                    ast::Argument::Simple(simple) => Some(simple),
                    _ => None,
                })
                .take_while(|arg| arg.syntax().text_range().start() <= range.end())
                .enumerate()
                .skip_while(|(_, arg)| arg.syntax().text_range().end() < range.start())
                .peekable();
            let Some(&(first, _)) = positional.peek() else {
                continue;
            };
            let Some(callable) = sema.resolve_call_expr(file, &call) else {
                continue;
            };
            // A *args boundary can itself be outside the visible range.
            let params = callable
                .params(db)
                .into_iter()
                .take_while(|(param, _)| !param.is_args_list(db) && !param.is_kwargs_dict(db))
                .skip(first);
            for ((_, simple), (param, _)) in positional.zip(params) {
                let Some(param_name) = param.name(db) else {
                    continue;
                };
                let name_str = param_name.as_str();
                if param_name.is_missing() || name_str.len() <= 1 {
                    continue;
                }
                if let Some(expr) = simple.expr()
                    && expr_matches_param_name(&expr, name_str)
                {
                    continue;
                }
                hints.push(InlayHint {
                    position: simple.syntax().text_range().start(),
                    label: format!("{name_str}="),
                    kind: InlayHintKind::Parameter,
                    padding_left: false,
                    padding_right: true,
                });
            }
        } else if let Some(def_stmt) = ast::DefStmt::cast(node.clone()) {
            if def_stmt.suite().and_then(|s| s.type_comment()).is_some() {
                continue;
            }
            let Some(colon_tok) = def_stmt
                .syntax()
                .children_with_tokens()
                .filter_map(pesto_syntax::SyntaxElement::into_token)
                .find(|tok| tok.kind() == pesto_syntax::T![:])
            else {
                continue;
            };
            let colon_pos = colon_tok.text_range().start();
            if colon_pos < range.start() || colon_pos > range.end() {
                continue;
            }
            let Some(callable) = sema.callable_for_def(file, def_stmt) else {
                continue;
            };
            let ret_ty = callable.ret_ty(db);
            if ret_ty.is_unknown_or_any() {
                continue;
            }
            hints.push(InlayHint {
                position: colon_pos,
                label: format!(" -> {}", ret_ty.display(db)),
                kind: InlayHintKind::Type,
                padding_left: false,
                padding_right: false,
            });
        } else if let Some(param) = ast::Parameter::cast(node) {
            if param.type_comment().is_some() {
                continue;
            }
            let (name_node, is_kwargs) = match &param {
                ast::Parameter::Simple(p) => (p.name(), false),
                ast::Parameter::KwargsDict(p) if p.type_annotation().is_none() => (p.name(), true),
                ast::Parameter::ArgsList(_) | ast::Parameter::KwargsDict(_) => continue,
            };
            let Some(name_node) = name_node else {
                continue;
            };
            let name_range = name_node.syntax().text_range();
            if name_range.end() < range.start() || name_range.start() > range.end() {
                continue;
            }
            let Some((_, ty)) = sema.resolve_param(file, &param) else {
                continue;
            };
            let display_ty = if is_kwargs {
                let Some(val_ty) = ty.dict_value_ty() else {
                    continue;
                };
                val_ty
            } else {
                ty
            };
            if display_ty.is_unknown_or_any() {
                continue;
            }
            hints.push(InlayHint {
                position: name_range.end(),
                label: format!(": {}", display_ty.display(db)),
                kind: InlayHintKind::Type,
                padding_left: false,
                padding_right: false,
            });
        }
    }

    hints.sort_by_key(|h| (h.position, matches!(h.kind, InlayHintKind::Parameter)));
    Some(hints)
}

#[cfg(test)]
mod tests {
    use pesto_syntax::TextRange;
    use pesto_syntax::TextSize;

    use super::InlayHintKind;
    use crate::Analysis;

    #[test]
    fn calls_without_visible_positional_arguments_skip_inference() {
        let code = r#"
def emit(first = 0, second = 0):
    return first

emit()
emit(first = 1, second = 2)
emit(*values)
emit(**options)
emit(11, second = 22)
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let snapshot = analysis.snapshot();
        let before = analysis.inference_stats();
        let offset = |needle| TextSize::of(&code[..code.find(needle).unwrap()]);
        for range in [
            TextRange::new(offset("emit()"), offset("(11")),
            TextRange::new(offset("second = 22"), TextSize::of(code)),
        ] {
            assert!(snapshot.inlay_hints(id, range).unwrap().unwrap().is_empty());
        }
        assert_eq!(analysis.inference_stats(), before);
    }

    #[test]
    fn positional_hints_keep_their_parameter_index_at_range_boundaries() {
        let code = r#"
def emit(first, second, *args, extra = 0):
    pass

emit(11, 22, 33, 44)
emit(first = emit(55, 66), second = 0)
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let snapshot = analysis.snapshot();
        for (number, expected) in [
            ("22", Some("second=")),
            ("44", None),
            ("55", Some("first=")),
        ] {
            let start = TextSize::of(&code[..code.find(number).unwrap()]);
            for boundary in [start, start + TextSize::of(number)] {
                let hints = snapshot
                    .inlay_hints(id, TextRange::empty(boundary))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    hints
                        .iter()
                        .map(|h| (h.label.as_str(), h.position))
                        .collect::<Vec<_>>(),
                    expected
                        .map(|label| (label, start))
                        .into_iter()
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn test_parameter_name_inlay_hints() {
        let code = r#"
def greet(greeting, target):
    return greeting + target

greet("hello", "world")
len("abc")
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let file_id = *fixture.path_to_file_id.values().next().unwrap();
        let range = TextRange::new(TextSize::from(0), TextSize::from(code.len() as u32));
        let hints = analysis
            .snapshot()
            .inlay_hints(file_id, range)
            .unwrap()
            .unwrap();
        let labels = hints
            .iter()
            .filter(|h| h.kind == InlayHintKind::Parameter)
            .map(|h| h.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["greeting=", "target="]);
    }

    #[test]
    fn test_skips_matching_name_and_single_char_param() {
        let code = r#"
def foo(a, target):
    return a

target = 1
foo(1, target)
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let file_id = *fixture.path_to_file_id.values().next().unwrap();
        let range = TextRange::new(TextSize::from(0), TextSize::from(code.len() as u32));
        let hints = analysis
            .snapshot()
            .inlay_hints(file_id, range)
            .unwrap()
            .unwrap();
        assert!(!hints.iter().any(|h| h.kind == InlayHintKind::Parameter));
    }

    #[test]
    fn test_module_bazel_version_inlay_hints() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use pesto_bazel::APIContext;
        use pesto_bazel::bzlmod::ModuleMetadata;
        use pesto_bazel::bzlmod::ResolvedModuleVersion;
        use pesto_common::FileInfo;
        use pesto_hir::Fixture;

        let (mut analysis, loader) = Analysis::new_for_test();
        analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
            metadata: HashMap::from([
                (
                    "a".to_string(),
                    ModuleMetadata {
                        name: "a".to_string(),
                        versions: vec!["2.0.0".to_string(), "1.0.0".to_string()],
                        ..Default::default()
                    },
                ),
                (
                    "b".to_string(),
                    ModuleMetadata {
                        name: "b".to_string(),
                        versions: vec!["1.0.0".to_string()],
                        ..Default::default()
                    },
                ),
                (
                    "c".to_string(),
                    ModuleMetadata {
                        name: "c".to_string(),
                        versions: vec!["1.0.0".to_string()],
                        yanked_versions: HashMap::from([("1.0.0".to_string(), "bad".to_string())]),
                        ..Default::default()
                    },
                ),
            ]),
            resolved: HashMap::from([(
                "a".to_string(),
                ResolvedModuleVersion {
                    version: "1.5.0".to_string(),
                    is_direct: true,
                    required_by: Vec::new(),
                },
            )]),
            ..Default::default()
        }));

        let code = r#"
bazel_dep(name = "a", version = "1.0.0")
bazel_dep(name = "b", version = "1.0.0")
bazel_dep(name = "c", version = "1.0.0")
"#;
        let mut fixture = Fixture::new(&mut analysis.db);
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            code,
            FileInfo {
                api_context: APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let hints = analysis
            .snapshot()
            .inlay_hints(
                file_id,
                TextRange::new(TextSize::from(0), TextSize::from(code.len() as u32)),
            )
            .unwrap()
            .unwrap();
        let labels: Vec<&str> = hints.iter().map(|h| h.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["→ resolved 1.5.0 · ⬆ 2.0.0", "✓ latest", "⚠ yanked"]
        );
    }

    #[test]
    fn test_inferred_func_type_inlay_hints() {
        let code = r#"
def greet(name, prefix = "hi"):
    return prefix + name
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let file_id = *fixture.path_to_file_id.values().next().unwrap();
        let range = TextRange::new(TextSize::from(0), TextSize::from(code.len() as u32));
        let hints = analysis
            .snapshot()
            .inlay_hints(file_id, range)
            .unwrap()
            .unwrap();
        let labels: Vec<&str> = hints
            .iter()
            .filter(|h| h.kind == InlayHintKind::Type)
            .map(|h| h.label.as_str())
            .collect();
        assert_eq!(labels, vec![": string", ": string", " -> string"]);
    }
}
