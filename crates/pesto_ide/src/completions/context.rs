//! Classify the original string token, or reparse with a temporary identifier
//! to recover the surrounding syntax when a name is missing at the cursor.

use pesto_bazel::APIContext;
use pesto_syntax::SyntaxNode;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;
use pesto_syntax::parse_module;

use super::labels;
use crate::bzlmod;

const NON_FILE_BUILD_ATTRS: &[&str] = &[
    "name",
    "visibility",
    "tags",
    "copts",
    "cxxopts",
    "conlyopts",
    "linkopts",
    "defines",
    "local_defines",
    "features",
    "deprecation",
    "distribs",
    "licenses",
    "exec_compatible_with",
    "target_compatible_with",
    "mnemonic",
    "cmd",
    "message",
    "outs",
    "size",
    "timeout",
    "compatible_with",
    "restricted_to",
    "test_suite",
    "shard_count",
    "flaky",
    "local",
    "args",
    "env",
];

pub(super) enum Context {
    NameRef(ast::NameRef),
    Definition,
    Dot(ast::Expression),
    Type,
    LoadModule(ast::String),
    LoadItem(ast::LoadStmt, ast::String),
    DictKey(ast::Expression),
    Module(bzlmod::ModuleStringKind),
    Label(ast::String),
    PackageFile(ast::String),
}

pub(super) fn analyze(
    api: &APIContext,
    root: &SyntaxNode,
    pos: TextSize,
    trigger: Option<&str>,
) -> Option<Context> {
    if matches!(trigger, Some("=" | "%")) {
        return None;
    }
    if let Some(context) = string_context(api, root, pos) {
        if let Context::Label(text) = &context {
            if trigger == Some("@")
                || (trigger == Some("-")
                    && *api != APIContext::Build
                    && !labels::is_label_call(text))
            {
                return None;
            }
        } else if trigger == Some("-") {
            return None;
        }
        return Some(context);
    }
    if matches!(trigger, Some("/" | "@" | "-")) {
        return None;
    }

    let mut text = root.text().to_string();
    let offset = usize::from(pos);
    if !text.is_char_boundary(offset) {
        return None;
    }
    text.insert_str(offset, "__PESTO_COMPLETION_MARKER");
    let parsed = parse_module(&text, &mut |_| {});
    let parent = parsed
        .syntax()
        .token_at_offset(pos)
        .right_biased()?
        .parent()?;
    if ast::PathType::can_cast(parent.kind()) || ast::PathSegment::can_cast(parent.kind()) {
        return Some(Context::Type);
    }
    if trigger == Some(":") {
        return None;
    }
    if let Some(name) = ast::NameRef::cast(parent.clone()) {
        return Some(Context::NameRef(name));
    }
    let name = ast::Name::cast(parent)?;
    Some(match ast::DotExpr::cast(name.syntax().parent()?) {
        Some(dot) => Context::Dot(dot.expr()?),
        None => Context::Definition,
    })
}

fn string_context(api: &APIContext, root: &SyntaxNode, pos: TextSize) -> Option<Context> {
    let token = root.token_at_offset(pos).right_biased()?;
    let parent = token.parent()?;
    let text = ast::String::cast(token)?;
    if ast::LoadModule::can_cast(parent.kind()) {
        return Some(Context::LoadModule(text));
    }
    if ast::LoadItem::can_cast(parent.kind()) {
        return Some(Context::LoadItem(
            ast::LoadStmt::cast(parent.parent()?)?,
            text,
        ));
    }
    let expr = ast::LiteralExpr::cast(parent)?;
    if let Some(receiver) = dict_receiver(&expr) {
        return Some(Context::DictKey(receiver));
    }
    if *api == APIContext::Module
        && let Some(kind) = bzlmod::classify_module_string(root, &expr, text.clone())
    {
        return Some(Context::Module(kind));
    }
    let (value, _) = labels::label_text(&text)?;
    if value.starts_with("//") || value.starts_with(':') {
        return Some(Context::Label(text));
    }
    if *api == APIContext::Build && !value.starts_with('@') {
        let attr = expr
            .syntax()
            .ancestors()
            .find_map(ast::KeywordArgument::cast)
            .and_then(|kw| kw.name()?.name());
        if !attr.is_some_and(|name| NON_FILE_BUILD_ATTRS.contains(&name.text())) {
            return Some(Context::PackageFile(text));
        }
    }
    None
}

fn dict_receiver(lit: &ast::LiteralExpr) -> Option<ast::Expression> {
    let parent = lit.syntax().parent()?;
    if let Some(index) = ast::IndexExpr::cast(parent.clone()) {
        return (index.index()?.syntax() == lit.syntax()).then(|| index.lhs())?;
    }
    if let Some(binary) = ast::BinaryExpr::cast(parent.clone()) {
        if binary.lhs()?.syntax() == lit.syntax()
            && matches!(binary.binary_op_info()?.1, ast::BinaryOp::MemberOp(_))
        {
            return binary.rhs();
        }
        return None;
    }
    let arg = ast::SimpleArgument::cast(parent)?;
    let args = ast::Arguments::cast(arg.syntax().parent()?)?;
    if args.arguments().next()?.syntax() != arg.syntax() {
        return None;
    }
    let call = ast::CallExpr::cast(args.syntax().parent()?)?;
    let ast::Expression::Dot(dot) = call.callee()? else {
        return None;
    };
    match dot.field()?.name()?.text() {
        "get" | "pop" | "setdefault" => dot.expr(),
        _ => None,
    }
}
