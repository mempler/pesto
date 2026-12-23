//! Identify which rule arguments carry labels. Declared attribute types take
//! precedence over native rule conventions and local-only load fallbacks.

use pesto_bazel::APIContext;
use pesto_hir::Name;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Database;

pub(crate) fn is_non_label_literal(
    db: &Database,
    file: pesto_common::File,
    lit: &ast::LiteralExpr,
) -> bool {
    classify(db, file, lit, LabelUse::Navigate) == LabelPosition::NonLabel
}

/// Reading a label in a conditional expression is useful. Editing the same
/// expression requires a direct argument or list element we can replace safely.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LabelUse {
    Navigate,
    Edit,
}

pub(super) fn classify(
    db: &Database,
    file: pesto_common::File,
    lit: &ast::LiteralExpr,
    usage: LabelUse,
) -> LabelPosition {
    if file.api_context(db) != APIContext::Build {
        return LabelPosition::Ambiguous;
    }
    let Some((kw, call)) = rule_argument(lit) else {
        return LabelPosition::Ambiguous;
    };
    let Some(value) = kw.expr() else {
        return LabelPosition::Ambiguous;
    };
    if usage == LabelUse::Edit && !direct_value(&value, lit) {
        return LabelPosition::Ambiguous;
    }
    if let ast::Expression::Dict(dict) = &value
        && is_label_dict_entry(db, file, &call, &kw, dict, lit)
    {
        return LabelPosition::Label;
    }
    if lit
        .syntax()
        .parent()
        .is_some_and(|p| ast::BinaryExpr::can_cast(p.kind()))
    {
        return LabelPosition::NonLabel;
    }
    let position = label_attribute(Some((db, file)), &kw, &call);
    // A label-typed attribute can contain a nested call such as glob().
    // Only its actual inputs inherit the attribute's label semantics.
    if position == LabelPosition::Label && file_input(&value, lit).is_none() {
        return LabelPosition::Ambiguous;
    }
    position
}

fn is_label_dict_entry(
    db: &Database,
    file: pesto_common::File,
    call: &ast::CallExpr,
    kw: &ast::KeywordArgument,
    dict: &ast::DictExpr,
    lit: &ast::LiteralExpr,
) -> bool {
    let Some(entry) = lit.syntax().parent().and_then(ast::DictEntry::cast) else {
        return false;
    };
    if entry.syntax().parent().as_ref() == Some(dict.syntax())
        && let Some(key) = entry.key()
        && let Some(name) = kw.name().and_then(|n| n.name())
        && let Some(func) = Semantics::new(db).resolve_call_expr(file, call)
    {
        return func.is_label_dict_entry(db, name.text(), key.syntax() == lit.syntax());
    }
    false
}

#[derive(PartialEq, Eq)]
pub(super) enum LabelPosition {
    Label,
    NonLabel,
    Ambiguous,
}

fn rule_argument(lit: &ast::LiteralExpr) -> Option<(ast::KeywordArgument, ast::CallExpr)> {
    let kw = lit
        .syntax()
        .ancestors()
        .find_map(ast::KeywordArgument::cast)?;
    let call = kw.syntax().ancestors().find_map(ast::CallExpr::cast)?;
    ast::Module::cast(call.syntax().parent()?)?;
    Some((kw, call))
}

fn direct_value(value: &ast::Expression, lit: &ast::LiteralExpr) -> bool {
    match value {
        ast::Expression::Literal(item) => item == lit,
        ast::Expression::List(list) => lit.syntax().parent().as_ref() == Some(list.syntax()),
        _ => false,
    }
}

fn label_attribute(
    context: Option<(&Database, pesto_common::File)>,
    kw: &ast::KeywordArgument,
    call: &ast::CallExpr,
) -> LabelPosition {
    let Some(name) = kw.name().and_then(|n| n.name()) else {
        return LabelPosition::Ambiguous;
    };
    let Some(ast::Expression::Name(callee)) = call.callee() else {
        return LabelPosition::Ambiguous;
    };
    if matches!(name.text(), "name" | "tags") {
        return LabelPosition::NonLabel;
    }

    // A user-defined rule can legally have a string attribute called "data".
    // Prefer its declared schema to conventions for native and well-known rules.
    if let Some((db, file)) = context {
        let sema = Semantics::new(db);
        let func = sema.resolve_call_expr(file, call);
        if let Some(label) = func
            .as_ref()
            .and_then(|f| f.is_label_attribute(db, name.text()))
        {
            return if label {
                LabelPosition::Label
            } else {
                LabelPosition::NonLabel
            };
        }
        if name.text() == "lint_config" && is_rust_rule_with_lint_config(db, &sema, file, &callee) {
            return LabelPosition::Label;
        }
        if func.is_some_and(|f| f.is_user_defined() || f.is_rule() || f.is_macro()) {
            return LabelPosition::Ambiguous;
        }
    }

    let Some(rule) = callee.name() else {
        return LabelPosition::Ambiguous;
    };
    match (rule.text(), name.text()) {
        ("alias", "actual")
        | ("test_suite", "tests")
        | ("filegroup", "srcs" | "data")
        | ("genrule", "srcs" | "tools")
        | (
            "cc_library" | "cc_binary" | "cc_test",
            "srcs" | "deps" | "data" | "hdrs" | "textual_hdrs" | "implementation_deps",
        )
        | ("py_library" | "py_binary" | "py_test", "srcs" | "deps" | "data" | "main")
        | (
            "java_library" | "java_binary" | "java_test",
            "srcs" | "deps" | "data" | "resources" | "runtime_deps" | "exports" | "plugins",
        )
        | (
            "rust_library" | "rust_binary" | "rust_test" | "rust_proc_macro",
            "srcs" | "deps" | "data" | "crate" | "crate_root" | "proc_macro_deps",
        ) => LabelPosition::Label,
        (_, "args" | "cmd" | "copts" | "linkopts" | "defines" | "features" | "deprecation") => {
            LabelPosition::NonLabel
        }
        _ => LabelPosition::Ambiguous,
    }
}

// Local-only analysis can see the load binding even when rules_rust's sources
// are unavailable. Use the exported name so aliases work and unrelated rules
// named rust_library cannot turn an ordinary string into a rename edit.
fn is_rust_rule_with_lint_config(
    db: &Database,
    sema: &Semantics<'_>,
    file: pesto_common::File,
    callee: &ast::NameRef,
) -> bool {
    let Some(scope) = sema.scope_for_expr(file, &callee.clone().into()) else {
        return false;
    };
    let defs = scope.resolve_name(&Name::from_ast_name_ref(callee.clone()));
    let [ScopeDef::LoadItem(item)] = defs.as_slice() else {
        return false;
    };
    let Some(module) = item.module_label(db) else {
        return false;
    };
    let Some(path) = module.strip_prefix("@rules_rust//rust:") else {
        return false;
    };
    let exported = item.name(db);
    let rule = exported.as_str();
    match rule {
        "rust_binary"
        | "rust_library"
        | "rust_proc_macro"
        | "rust_test"
        | "rust_dylib_library"
        | "rust_shared_library"
        | "rust_static_library" => path == "defs.bzl" || path.strip_suffix(".bzl") == Some(rule),
        "rust_cdylib_library" => path == "rust_cdylib_library.bzl",
        _ => false,
    }
}

// Recognize literal lists joined with +, but never a fragment of a computed
// string. A select condition is not an input, only the branch value is.
fn file_input(value: &ast::Expression, lit: &ast::LiteralExpr) -> Option<()> {
    let mut input = lit.syntax().clone();
    if let Some(list) = input.parent().and_then(ast::ListExpr::cast) {
        input = list.syntax().clone();
        while let Some(binary) = input.parent().and_then(ast::BinaryExpr::cast) {
            let (_, ast::BinaryOp::Arith(ast::ArithOp::Add)) = binary.binary_op_info()? else {
                return None;
            };
            input = binary.syntax().clone();
        }
    }
    if &input == value.syntax() {
        return Some(());
    }
    let ast::Expression::Call(select) = value else {
        return None;
    };
    let ast::Argument::Simple(arg) = select.arguments()?.arguments().next()? else {
        return None;
    };
    let entry = ast::DictEntry::cast(input.parent()?)?;
    (select.callee()?.syntax().text() == "select"
        && entry.syntax().parent().as_ref() == Some(arg.expr()?.syntax())
        && entry.value()?.syntax() == &input)
        .then_some(())
}

// Navigation can follow more inputs than can safely be rewritten by rename.
pub(super) fn file_rule_range(
    context: Option<(&Database, pesto_common::File)>,
    lit: &ast::LiteralExpr,
) -> Option<TextRange> {
    let (kw, call) = rule_argument(lit)?;
    let value = kw.expr()?;
    let name = kw.name()?.name()?;
    let matches = if let ast::Expression::Dict(dict) = value {
        let (db, file) = context?;
        is_label_dict_entry(db, file, &call, &kw, &dict, lit)
    } else {
        file_input(&value, lit)?;
        match label_attribute(context, &kw, &call) {
            LabelPosition::Label => true,
            LabelPosition::NonLabel => false,
            // Legacy macros don't expose a schema. Use the customary file
            // arguments only in the absence of an explicit attribute type.
            LabelPosition::Ambiguous => matches!(
                name.text(),
                "src" | "srcs" | "hdrs" | "data" | "tools" | "compile_data" | "crate_root"
            ),
        }
    };
    matches.then_some(call.callee()?.syntax().text_range())
}
