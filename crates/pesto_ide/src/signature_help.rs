use std::fmt::Write;

use pesto_common::Db as _;
use pesto_hir::DisplayWithDb;
use pesto_hir::Semantics;
use pesto_syntax::T;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::Direction;

use crate::Database;
use crate::FilePosition;
use crate::hover::format::format_doc_markdown;
use crate::util::pick_best_token;

const DEFAULT_ACTIVE_PARAMETER_INDEX: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureHelp {
    pub signatures: Vec<SignatureInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureInfo {
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Option<Vec<ParameterInfo>>,
    pub active_parameter: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterInfo {
    pub label: String,
    pub documentation: Option<String>,
}

pub(crate) fn signature_help(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
) -> Option<SignatureHelp> {
    let sema = Semantics::new(db);
    let file = db.get_file(file_id)?;
    if !file.api_context(db).is_starlark() {
        return None;
    }
    let parse = sema.parse(file);
    let token = pick_best_token(parse.syntax(db).token_at_offset(pos), |kind| match kind {
        // '(', ')', and ',' are typically the main tokens in a call expression that are not part of
        // one of the arguments.
        T!['('] | T![')'] | T![,] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;

    // Find the argument node containing the current token.
    let expr = token.parent_ancestors().find_map(ast::CallExpr::cast)?;
    let func = sema.resolve_call_expr(file, &expr)?;
    // Check if token's direct parent is an `Arguments` node. If so, that means we are at a ',', '(', or ')'.
    // The active parameter index is equal to the number of commas that we see to the left (including ourselves).
    // If the number of commas is greater than the number of arguments in the CallExpr, then
    // the active parameter is considered fake.
    let active_arg = if ast::Arguments::can_cast(token.parent()?.kind()) {
        token
            .siblings_with_tokens(Direction::Prev)
            .filter_map(pesto_syntax::SyntaxElement::into_token)
            .filter(|token| token.kind() == T![,])
            .count()
    } else {
        // Otherwise, check if there is a parent `Argument` node. If so, the active parameter index
        // is equal to the number of `Argument`s to the left of us. The active parameter is never fake
        // in this scenario.
        let arg = token.parent_ancestors().find_map(ast::Argument::cast)?;
        arg.syntax()
            .siblings(Direction::Prev)
            .skip(1)
            .filter_map(ast::Argument::cast)
            .count()
    };

    let mut params = func.params(db);
    // Keep broad macro signatures compact. Expand only the active forwarded
    // keyword, using the same evidence as hover and completion.
    let forwarded = if let Some(index) = params.iter().position(|(p, _)| p.is_kwargs_dict(db))
        && let Some(ast::Argument::Keyword(keyword)) = expr.arguments()?.arguments().nth(active_arg)
        && let Some(name) = keyword.name().and_then(|name| name.name())
        && let Some(param) = func
            .forwarded_kwargs_params(db)
            .into_iter()
            .find(|(p, _)| p.name(db).is_some_and(|n| n.as_str() == name.text()))
    {
        params.insert(index, param);
        Some(index)
    } else {
        None
    };
    let param_labels: Vec<String> = params
        .iter()
        .map(|(param, ty)| {
            let mut s = String::new();
            if param.is_args_list(db) {
                s.push('*');
            } else if param.is_kwargs_dict(db) {
                s.push_str("**");
            }

            match param.name(db) {
                Some(name) if !name.is_missing() && !name.as_str().is_empty() => {
                    s.push_str(name.as_str());

                    let ty = if param.is_args_list(db) {
                        ty.variable_tuple_element_ty()
                    } else if param.is_kwargs_dict(db) {
                        ty.dict_value_ty()
                    } else {
                        ty.clone().into()
                    };

                    match ty {
                        Some(ty) if !ty.is_unknown() => {
                            let _ = write!(&mut s, ": {}", ty.display(db));
                        }
                        _ => {}
                    }

                    match param.default_value(db) {
                        Some(default_value) if !default_value.is_empty() => {
                            s.push_str(" = ");
                            s.push_str(&default_value);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }

            s
        })
        .collect();

    // Construct the labels for the function signature.
    // TODO(withered-magic): Some of this logic is duplicated from the `DisplayWithDb` implementation on `TyKind`.
    let mut label = String::new();
    label.push_str("def ");
    label.push_str(func.name(db).as_str());
    label.push('(');

    let is_rule_or_tag = func.is_rule() || func.is_tag() || func.is_macro();
    if is_rule_or_tag {
        label.push('*');
    }

    for (index, param_label) in param_labels.iter().enumerate() {
        if index > 0 || is_rule_or_tag {
            label.push_str(", ");
        }
        if forwarded == Some(index)
            && !params[..index]
                .iter()
                .any(|(param, _)| param.is_args_list(db))
        {
            label.push_str("*, ");
        }
        label.push_str(param_label);
    }

    label.push_str(") -> ");
    let _ = write!(&mut label, "{}", func.ret_ty(db).display(db));

    let active_parameter = forwarded
        .or_else(|| sema.resolve_call_expr_active_param(file, &expr, active_arg))
        .unwrap_or(DEFAULT_ACTIVE_PARAMETER_INDEX); // active_parameter defaults to 0, so we just add a crazy high value here to avoid a false positive

    Some(SignatureHelp {
        signatures: vec![SignatureInfo {
            label,
            documentation: func.doc(db).map(|doc| format_doc_markdown(&doc)),
            parameters: Some(
                params
                    .into_iter()
                    .zip(param_labels.into_iter())
                    .map(|((param, _), label)| ParameterInfo {
                        label,
                        documentation: param.doc(db).map(|doc| format_doc_markdown(&doc)),
                    })
                    .collect(),
            ),
            active_parameter: Some(active_parameter),
        }],
    })
}

#[cfg(test)]
mod tests {
    use crate::Analysis;
    use crate::FilePosition;

    #[test]
    fn test_signature_help_inferred_types_and_defaults() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
def greet(name, prefix = "hi", **kwargs):
    return prefix + name

greet("wo$0rld")
"#,
        );
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let help = analysis
            .snapshot()
            .signature_help(FilePosition { file_id, pos })
            .unwrap()
            .unwrap();
        assert_eq!(
            help.signatures[0].label,
            "def greet(name: string, prefix: string = \"hi\", **kwargs) -> string"
        );
    }
}

#[cfg(test)]
mod forwarded_tests {
    use crate::Analysis;
    use crate::FilePosition;

    #[test]
    fn forwarded_parameters_have_a_type_and_active_index() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
def cc_binary(name, features, linkstatic, defines):
    # type: (string, list[string], bool, list[string]) -> None
    pass
def kernel_cc_binary(name, linker_script, **kwargs):
    cc_binary(name = name + "_elf", features = ["dbg"], linkstatic = True, **kwargs)

kernel_cc_binary("kernel", "script.ld", defines = ["$0DEBUG"])
"#,
        );
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let snapshot = analysis.snapshot();
        let help = snapshot
            .signature_help(FilePosition { file_id, pos })
            .unwrap()
            .unwrap();
        let signature = &help.signatures[0];
        let index = signature.active_parameter.unwrap();
        assert_eq!(
            signature
                .parameters
                .as_ref()
                .unwrap()
                .get(index)
                .map(|p| p.label.as_str()),
            Some("defines: list[string]"),
            "{signature:?}"
        );
        assert!(!signature.label.contains("linkstatic") && !signature.label.contains("features"));
    }

    #[test]
    fn loaded_macro_reports_forwarded_keyword_from_inner_function() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "@aspect_rules_js//js:defs.bzl",
            r#"
def _run(name, chdir, args):
    # type: (string, string, list[string]) -> None
    pass

def js_run_binary(name, **kwargs):
    _run(name = name, **kwargs)
"#,
        );
        fixture.add_file(
            &mut analysis.db,
            "@crates//:crates.bzl",
            r#"
def all_crate_deps():
    return ["@crates//:anyhow"]
"#,
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "//editors/code:BUILD.bazel",
            r#"
load("@crates//:crates.bzl", "all_crate_deps")
load("@aspect_rules_js//js:defs.bzl", "js_run_binary")
deps = all_crate_deps() + ["//crates/pesto_ide"]
js_run_binary(name = "bundle", args = ["$0--production"])
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let snapshot = analysis.snapshot();
        let help = snapshot
            .signature_help(FilePosition { file_id, pos })
            .unwrap()
            .unwrap();
        let signature = &help.signatures[0];
        let index = signature.active_parameter.unwrap();
        assert_eq!(
            signature
                .parameters
                .as_ref()
                .unwrap()
                .get(index)
                .map(|p| p.label.as_str()),
            Some("args: list[string]"),
            "{signature:?}"
        );
        assert_eq!(signature.label.matches("name:").count(), 1);
    }
}
