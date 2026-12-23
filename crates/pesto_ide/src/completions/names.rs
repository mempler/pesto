//! Starlark identifiers, keyword arguments, fields, dictionary keys and types.

use std::collections::HashSet;
use std::fmt::Write as _;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::File;
use pesto_hir::DisplayWithDb;
use pesto_hir::Param;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::SyntaxKind::*;
use pesto_syntax::SyntaxNode;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use rustc_hash::FxHashMap;

use super::CompletionItem;
use super::CompletionItemKind as Kind;
use super::CompletionMode;
use super::CompletionRelevance;
use super::format_doc;
use super::loads;
use super::modules;
use crate::Database;
use crate::FilePosition;
use crate::bzlmod;

const BUILTIN_TYPE_NAMES: &[&str] = &[
    "None", "NoneType", "Any", "bool", "int", "float", "string", "bytes", "list", "tuple", "dict",
    "range", "set", "Optional", "Union", "Sequence", "Iterable", "Callable", "callable", "depset",
    "Target", "rule", "macro", "struct", "Label",
];

pub(super) fn references(
    db: &Database,
    pos: FilePosition,
    root: &SyntaxNode,
    name_ref: &ast::NameRef,
    allow_snippets: bool,
    items: &mut Vec<CompletionItem>,
) {
    let Some(file) = db.get_file(pos.file_id) else {
        return;
    };
    let sema = Semantics::new(db);
    if let Some(args) = name_ref
        .syntax()
        .parent()
        .and_then(ast::SimpleArgument::cast)
        .and_then(|arg| arg.syntax().parent())
        .and_then(ast::Arguments::cast)
    {
        parameters(db, file, &args, items);
    }
    let mut in_def = false;
    let mut in_for = false;
    for ancestor in name_ref.syntax().ancestors() {
        match ancestor.kind() {
            LOOP_VARIABLES => return,
            DEF_STMT => in_def = true,
            FOR_STMT if !in_def => in_for = true,
            _ => {}
        }
    }
    let standalone = name_ref
        .syntax()
        .parent()
        .is_none_or(|node| matches!(node.kind(), MODULE | SUITE));
    let is_module = file.api_context(db) == APIContext::Module;
    let proxies = (is_module && is_proxy_argument(name_ref))
        .then(|| bzlmod::extract_use_extension_bindings(root));
    keywords(items, &["True", "False", "None"]);
    let names: FxHashMap<_, _> = sema.scope_for_offset(file, pos.pos).names().collect();
    for (name, def) in names {
        let ty = def.ty(db);
        let mut item = CompletionItem::symbol(db, &name, &def, &ty);
        if !def.is_user_defined() {
            item.relevance = CompletionRelevance::Builtin;
        }
        if let Some(bindings) = &proxies {
            if let Some((bzl_file, ext_name)) = bindings.get(name.as_str()) {
                item.relevance = CompletionRelevance::Ranked(0);
                item.detail = Some(format!("module_extension_proxy ({bzl_file} % {ext_name})"));
            } else if ty.is_module_extension_proxy() {
                item.relevance = CompletionRelevance::Ranked(0);
            }
        }
        if standalone
            && allow_snippets
            && let Some(snippet) = snippet(db, name.as_str(), &ty, is_module)
        {
            item.mode = Some(CompletionMode::InsertText(snippet));
            item.is_snippet = true;
        }
        items.push(item);
    }
    if standalone {
        keywords(items, &["def", "if", "for", "load", "pass", "lambda"]);
        if in_def {
            keywords(items, &["return"]);
        }
        if in_for {
            keywords(items, &["break", "continue"]);
        }
    }
    loads::auto_imports(db, pos.file_id, items);
}

fn keywords(items: &mut Vec<CompletionItem>, words: &[&str]) {
    items.extend(
        words
            .iter()
            .map(|&word| CompletionItem::new(word, Kind::Keyword)),
    );
}

fn is_proxy_argument(name_ref: &ast::NameRef) -> bool {
    let Some(arg) = name_ref.syntax().parent().and_then(ast::Argument::cast) else {
        return false;
    };
    let Some(args) = arg.syntax().parent().and_then(ast::Arguments::cast) else {
        return false;
    };
    let proxy = match &arg {
        ast::Argument::Simple(_) => args
            .arguments()
            .next()
            .is_some_and(|first| first.syntax() == arg.syntax()),
        ast::Argument::Keyword(kw) => kw
            .name()
            .and_then(|n| n.name())
            .is_some_and(|n| n.text() == "extension_proxy"),
        _ => false,
    };
    proxy
        && args
            .syntax()
            .parent()
            .and_then(ast::CallExpr::cast)
            .and_then(|call| match call.callee()? {
                ast::Expression::Name(n) => n.name(),
                _ => None,
            })
            .is_some_and(|callee| {
                matches!(callee.text(), "use_repo" | "override_repo" | "inject_repo")
            })
}

fn parameter(name: &str, detail: Option<String>, documentation: Option<String>) -> CompletionItem {
    CompletionItem {
        mode: Some(CompletionMode::InsertText(format!("{name} = "))),
        detail,
        documentation,
        relevance: CompletionRelevance::Parameter,
        ..CompletionItem::new(format!("{name}="), Kind::Variable)
    }
}

fn parameters(db: &Database, file: File, args: &ast::Arguments, items: &mut Vec<CompletionItem>) {
    let Some(ty) = args
        .syntax()
        .parent()
        .and_then(ast::CallExpr::cast)
        .and_then(|call| call.callee())
        .and_then(|expr| Semantics::new(db).type_of_expr(file, &expr))
    else {
        return;
    };
    let mut seen: HashSet<_> = args
        .arguments()
        .filter_map(|arg| match arg {
            ast::Argument::Keyword(kw) => Some(kw.name()?.name()?.text().to_string()),
            _ => None,
        })
        .collect();
    // Prefer declared parameters, then forwarded parameters, then inferred
    // **kwargs keys. Earlier sources reserve their names even if positional.
    let mut add = |param: Param, ty: Type| {
        if let Some(name) = param.name(db)
            && !name.is_missing()
            && seen.insert(name.to_string())
            && !param.is_args_list(db)
            && !param.is_kwargs_dict(db)
            && !param.is_positional_only(db)
        {
            items.push(parameter(
                name.as_str(),
                Some(ty.display(db).to_string()),
                format_doc(param.doc(db)),
            ));
        }
    };
    let mut kwargs = Vec::new();
    for (param, ty) in ty.params(db) {
        if param.is_kwargs_dict(db) {
            kwargs.push(ty);
        } else {
            add(param, ty);
        }
    }
    for (param, ty) in ty.forwarded_kwargs_params(db) {
        add(param, ty);
    }
    for ty in kwargs {
        if let Some(keys) = ty.known_keys_with_tys(db) {
            for (key, ty) in keys {
                if seen.insert(key.clone()) {
                    let detail = (!ty.is_unknown_or_any()).then(|| ty.display(db).to_string());
                    items.push(parameter(&key, detail, None));
                }
            }
        }
    }
}

fn snippet(db: &Database, name: &str, ty: &Type, is_module: bool) -> Option<String> {
    if is_module && let Some(directive) = modules::directive_snippet(name) {
        return Some(directive.to_owned());
    }
    if !ty.is_macro_or_rule() {
        return None;
    }
    let mandatory: Vec<String> = ty
        .params(db)
        .into_iter()
        .filter(|(p, _)| !p.is_args_list(db) && !p.is_kwargs_dict(db) && p.is_mandatory(db))
        .filter_map(|(p, _)| {
            p.name(db)
                .filter(|n| !n.is_missing())
                .map(|n| n.to_string())
        })
        .collect();
    if mandatory.is_empty() {
        None
    } else {
        let mut snippet = format!("{name}(\n");
        for (idx, attr) in mandatory.iter().enumerate() {
            let tab = idx + 1;
            if attr == "name" {
                let _ = writeln!(snippet, "    name = \"${{{tab}}}\",");
            } else {
                let _ = writeln!(snippet, "    {attr} = ${{{tab}}},");
            }
        }
        snippet.push_str(")$0");
        Some(snippet)
    }
}

pub(super) fn fields(db: &Database, ty: Type, items: &mut Vec<CompletionItem>) {
    for (field, ty) in ty.fields(db) {
        let kind = if ty.is_callable() {
            Kind::Function
        } else {
            Kind::Field
        };
        items.push(CompletionItem {
            detail: Some(ty.display(db).to_string()),
            documentation: format_doc(Some(field.doc(db))),
            ..CompletionItem::new(field.name(db).to_string(), kind)
        });
    }
}

pub(super) fn dict_keys(db: &Database, ty: Type, items: &mut Vec<CompletionItem>) -> Option<()> {
    for (key, ty) in ty.known_keys_with_tys(db)? {
        items.push(CompletionItem {
            detail: (!ty.is_unknown_or_any()).then(|| ty.display(db).to_string()),
            ..CompletionItem::new(key, Kind::Constant)
        });
    }
    Some(())
}

pub(super) fn types(db: &Database, file: File, pos: TextSize, items: &mut Vec<CompletionItem>) {
    let mut seen = HashSet::new();
    for &name in BUILTIN_TYPE_NAMES {
        if seen.insert(name.to_owned()) {
            items.push(CompletionItem::new(name, Kind::Class));
        }
    }
    let sema = Semantics::new(db);
    for (name, doc) in sema.builtin_type_names() {
        if seen.insert(name.clone()) {
            items.push(CompletionItem {
                detail: Some("builtin type".to_string()),
                documentation: format_doc(Some(doc)),
                relevance: CompletionRelevance::Builtin,
                ..CompletionItem::new(name, Kind::Class)
            });
        }
    }
    for (name, def) in sema.scope_for_offset(file, pos).names() {
        let ty = def.ty(db);
        if ty.is_provider() && seen.insert(name.to_string()) {
            items.push(CompletionItem {
                detail: Some("provider".to_string()),
                documentation: format_doc(ty.doc(db)),
                ..CompletionItem::new(name.to_string(), Kind::Class)
            });
        }
    }
}
