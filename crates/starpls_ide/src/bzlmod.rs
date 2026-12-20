use std::collections::HashMap;
use std::collections::HashSet;

use starpls_bazel::APIContext;
use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::SyntaxNode;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::Database;

const OVERRIDE_DIRECTIVES: &[&str] = &[
    "single_version_override",
    "multiple_version_override",
    "archive_override",
    "git_override",
    "local_path_override",
];

const NON_REGISTRY_OVERRIDES: &[&str] =
    &["local_path_override", "git_override", "archive_override"];

#[derive(Clone, Debug)]
pub(crate) struct BazelDepCall {
    pub(crate) call_range: TextRange,
    pub(crate) name: String,
    pub(crate) name_range: TextRange,
    pub(crate) repo_name: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) version_range: Option<TextRange>,
    pub(crate) version_inner_range: Option<TextRange>,
}

#[derive(Clone, Debug)]
pub(crate) struct UseExtensionCall {
    pub(crate) binding_name: Option<String>,
    pub(crate) bzl_file: String,
    pub(crate) ext_name: String,
    pub(crate) ext_name_range: TextRange,
    pub(crate) is_repo_rule: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct UseRepoEntry {
    pub(crate) local_name: String,
    pub(crate) original_name: String,
    pub(crate) range: TextRange,
}

#[derive(Clone, Debug)]
pub(crate) struct UseRepoCall {
    pub(crate) directive: String,
    pub(crate) proxy_name: String,
    pub(crate) repos: Vec<UseRepoEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct OverrideCall {
    pub(crate) directive: String,
    pub(crate) call_range: TextRange,
    pub(crate) module_name: String,
    pub(crate) module_name_range: TextRange,
    pub(crate) version: Option<String>,
    pub(crate) version_range: Option<TextRange>,
    pub(crate) version_inner_range: Option<TextRange>,
}

pub(crate) enum ModuleStringKind {
    BazelDepName {
        text: ast::String,
    },
    OverrideModuleName {
        text: ast::String,
    },
    ModuleVersion {
        module_name: String,
        text: ast::String,
    },
    ExtensionBzlFile {
        is_include: bool,
        text: ast::String,
    },
    ExtensionSymbolName {
        bzl_file: String,
        is_repo_rule: bool,
        text: ast::String,
    },
    UseRepoName {
        directive: String,
        proxy_name: String,
        bzl_file: String,
        ext_name: String,
        is_kw_value: bool,
        already_imported: HashSet<String>,
        text: ast::String,
    },
    ToolchainOrPlatformLabel {
        text: ast::String,
    },
}

pub(crate) fn is_module_file(db: &Database, file_id: FileId) -> bool {
    db.get_file(file_id)
        .is_some_and(|file| file.api_context(db) == Some(APIContext::Module))
}

pub(crate) fn is_non_external_module_file(db: &Database, file_id: FileId) -> bool {
    db.get_file(file_id).is_some_and(|file| {
        matches!(
            file.info(db),
            Some(FileInfo::Bazel {
                api_context: APIContext::Module,
                is_external: false,
            })
        )
    })
}

pub(crate) fn inner_string_range(tok: &ast::String) -> Option<TextRange> {
    let tok_range = tok.syntax().text_range();
    if let Some((val, offset)) = tok.value_and_offset() {
        let start = tok_range.start() + TextSize::from(offset);
        let end = start + TextSize::from(val.len() as u32);
        return Some(TextRange::new(start, end));
    }
    // Fallback for unterminated string literals while typing.
    let raw = tok.syntax().text();
    let trimmed = raw.trim_start_matches(['r', 'b']);
    let quote_len = if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
        3
    } else if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        1
    } else {
        return None;
    };
    let offset = (raw.len() - trimmed.len() + quote_len) as u32;
    let start = tok_range.start() + TextSize::from(offset);
    let end = tok_range.end();
    (start <= end).then_some(TextRange::new(start, end))
}

fn string_literal_token(expr: &ast::Expression) -> Option<ast::String> {
    let ast::Expression::Literal(lit) = expr else {
        return None;
    };
    match lit.kind() {
        ast::LiteralKind::String(tok) => Some(tok),
        _ => None,
    }
}

fn string_arg_from_call(
    args: &ast::Arguments,
    pos: usize,
    kw_name: &str,
) -> Option<(String, ast::String)> {
    let mut pos_idx = 0usize;
    for arg in args.arguments() {
        match arg {
            ast::Argument::Simple(simple) => {
                if pos_idx == pos {
                    if let Some(tok) = simple.expr().as_ref().and_then(string_literal_token) {
                        if let Some(val) = tok.value() {
                            return Some((val.to_string(), tok));
                        }
                    }
                }
                pos_idx += 1;
            }
            ast::Argument::Keyword(kw)
                if kw
                    .name()
                    .and_then(|n| n.name())
                    .is_some_and(|n| n.text() == kw_name) =>
            {
                if let Some(tok) = kw.expr().as_ref().and_then(string_literal_token) {
                    if let Some(val) = tok.value() {
                        return Some((val.to_string(), tok));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn call_callee_name(call: &ast::CallExpr) -> Option<String> {
    let ast::Expression::Name(name_ref) = call.callee()? else {
        return None;
    };
    Some(name_ref.name()?.text().to_string())
}

fn parse_bazel_dep_call(call: &ast::CallExpr) -> Option<BazelDepCall> {
    if call_callee_name(call).as_deref() != Some("bazel_dep") {
        return None;
    }
    let args = call.arguments()?;
    let (name, name_tok) = string_arg_from_call(&args, 0, "name")?;
    if name.is_empty() {
        return None;
    }
    let name_range = name_tok.syntax().text_range();
    let repo_name = string_arg_from_call(&args, usize::MAX, "repo_name").map(|(v, _)| v);
    let (version, version_range, version_inner_range) =
        match string_arg_from_call(&args, 1, "version") {
            Some((ver, tok)) => (
                Some(ver),
                Some(tok.syntax().text_range()),
                inner_string_range(&tok),
            ),
            None => (None, None, None),
        };
    Some(BazelDepCall {
        call_range: call.syntax().text_range(),
        name,
        name_range,
        repo_name,
        version,
        version_range,
        version_inner_range,
    })
}

fn parse_override_call(call: &ast::CallExpr) -> Option<OverrideCall> {
    let directive = call_callee_name(call)?;
    if !OVERRIDE_DIRECTIVES.contains(&directive.as_str()) {
        return None;
    }
    let args = call.arguments()?;
    let (module_name, name_tok) = string_arg_from_call(&args, 0, "module_name")?;
    if module_name.is_empty() {
        return None;
    }
    let (version, version_range, version_inner_range) = if directive == "single_version_override" {
        match string_arg_from_call(&args, 1, "version") {
            Some((ver, tok)) => (
                Some(ver),
                Some(tok.syntax().text_range()),
                inner_string_range(&tok),
            ),
            None => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    Some(OverrideCall {
        directive,
        call_range: call.syntax().text_range(),
        module_name,
        module_name_range: name_tok.syntax().text_range(),
        version,
        version_range,
        version_inner_range,
    })
}

pub(crate) fn extract_bazel_deps(root: &SyntaxNode) -> Vec<BazelDepCall> {
    let Some(module) = ast::Module::cast(root.clone()) else {
        return Vec::new();
    };
    let mut deps = Vec::new();
    for stmt in module.statements() {
        if let ast::Statement::Expr(ast::Expression::Call(call)) = stmt {
            if let Some(dep) = parse_bazel_dep_call(&call) {
                deps.push(dep);
            }
        }
    }
    deps
}

pub(crate) fn extract_overrides(root: &SyntaxNode) -> Vec<OverrideCall> {
    let Some(module) = ast::Module::cast(root.clone()) else {
        return Vec::new();
    };
    let mut overrides = Vec::new();
    for stmt in module.statements() {
        if let ast::Statement::Expr(ast::Expression::Call(call)) = stmt {
            if let Some(ov) = parse_override_call(&call) {
                overrides.push(ov);
            }
        }
    }
    overrides
}

pub(crate) fn extract_non_registry_overridden_modules(root: &SyntaxNode) -> HashSet<String> {
    extract_overrides(root)
        .into_iter()
        .filter(|ov| NON_REGISTRY_OVERRIDES.contains(&ov.directive.as_str()))
        .map(|ov| ov.module_name)
        .collect()
}

pub(crate) fn extract_declared_module_names(root: &SyntaxNode) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for dep in extract_bazel_deps(root) {
        if seen.insert(dep.name.clone()) {
            names.push(dep.name);
        }
    }
    names
}

pub(crate) fn extract_use_extension_bindings(
    root: &SyntaxNode,
) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    for call in extract_use_extension_calls(root) {
        if !call.is_repo_rule {
            if let Some(binding) = call.binding_name {
                map.insert(binding, (call.bzl_file, call.ext_name));
            }
        }
    }
    map
}

pub(crate) fn extract_use_extension_calls(root: &SyntaxNode) -> Vec<UseExtensionCall> {
    let mut out = Vec::new();
    let Some(module) = ast::Module::cast(root.clone()) else {
        return out;
    };
    for stmt in module.statements() {
        let (binding_name, call) = match stmt {
            ast::Statement::Assign(assign) => {
                let binding = match assign.lhs() {
                    Some(ast::Expression::Name(lhs)) => lhs.name().map(|n| n.text().to_string()),
                    _ => None,
                };
                match assign.rhs() {
                    Some(ast::Expression::Call(call)) => (binding, call),
                    _ => continue,
                }
            }
            ast::Statement::Expr(ast::Expression::Call(call)) => (None, call),
            _ => continue,
        };
        let Some(callee) = call_callee_name(&call) else {
            continue;
        };
        let (file_kw, name_kw, is_repo_rule) = match callee.as_str() {
            "use_extension" => ("extension_bzl_file", "extension_name", false),
            "use_repo_rule" => ("repo_rule_bzl_file", "repo_rule_name", true),
            _ => continue,
        };
        let Some(args) = call.arguments() else {
            continue;
        };
        let Some((bzl_file, _)) = string_arg_from_call(&args, 0, file_kw) else {
            continue;
        };
        let Some((ext_name, ext_tok)) = string_arg_from_call(&args, 1, name_kw) else {
            continue;
        };
        out.push(UseExtensionCall {
            binding_name,
            bzl_file,
            ext_name,
            ext_name_range: ext_tok.syntax().text_range(),
            is_repo_rule,
        });
    }
    out
}

fn proxy_name_from_args(args: &ast::Arguments) -> Option<String> {
    let first_arg = args.arguments().next()?;
    match first_arg {
        ast::Argument::Simple(s) => match s.expr()? {
            ast::Expression::Name(n) => Some(n.name()?.text().to_string()),
            _ => None,
        },
        ast::Argument::Keyword(k)
            if k.name()
                .and_then(|n| n.name())
                .is_some_and(|n| n.text() == "extension_proxy") =>
        {
            match k.expr()? {
                ast::Expression::Name(n) => Some(n.name()?.text().to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) fn extract_use_repo_calls(root: &SyntaxNode) -> Vec<UseRepoCall> {
    let mut out = Vec::new();
    let Some(module) = ast::Module::cast(root.clone()) else {
        return out;
    };
    for stmt in module.statements() {
        let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
            continue;
        };
        let Some(directive) = call_callee_name(&call) else {
            continue;
        };
        if !matches!(
            directive.as_str(),
            "use_repo" | "override_repo" | "inject_repo"
        ) {
            continue;
        }
        let Some(args) = call.arguments() else {
            continue;
        };
        let Some(proxy_name) = proxy_name_from_args(&args) else {
            continue;
        };
        let mut repos = Vec::new();
        for (idx, arg) in args.arguments().enumerate() {
            match arg {
                ast::Argument::Simple(s) if idx > 0 => {
                    if let Some(tok) = s.expr().as_ref().and_then(string_literal_token) {
                        if let Some(val) = tok.value() {
                            repos.push(UseRepoEntry {
                                local_name: val.to_string(),
                                original_name: val.to_string(),
                                range: tok.syntax().text_range(),
                            });
                        }
                    }
                }
                ast::Argument::Keyword(kw) => {
                    let Some(kw_name) = kw.name().and_then(|n| n.name()) else {
                        continue;
                    };
                    if kw_name.text() == "extension_proxy" {
                        continue;
                    }
                    if let Some(tok) = kw.expr().as_ref().and_then(string_literal_token) {
                        if let Some(val) = tok.value() {
                            repos.push(UseRepoEntry {
                                local_name: kw_name.text().to_string(),
                                original_name: val.to_string(),
                                range: tok.syntax().text_range(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        out.push(UseRepoCall {
            directive,
            proxy_name,
            repos,
        });
    }
    out
}

pub(crate) fn extract_tag_declared_repos(
    root: &SyntaxNode,
    proxy_name: &str,
) -> Vec<(String, TextRange)> {
    let mut out = Vec::new();
    let Some(module) = ast::Module::cast(root.clone()) else {
        return out;
    };
    for stmt in module.statements() {
        let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
            continue;
        };
        let Some(ast::Expression::Dot(dot)) = call.callee() else {
            continue;
        };
        let Some(ast::Expression::Name(recv)) = dot.expr() else {
            continue;
        };
        if !recv.name().is_some_and(|n| n.text() == proxy_name) {
            continue;
        }
        let Some(args) = call.arguments() else {
            continue;
        };
        for kw_name in ["name", "hub_name"] {
            if let Some((repo, _)) = string_arg_from_call(&args, usize::MAX, kw_name) {
                if !repo.is_empty() {
                    out.push((repo, call.syntax().text_range()));
                }
            }
        }
    }
    out
}

pub(crate) fn extract_visible_repos(root: &SyntaxNode) -> Vec<(String, &'static str)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |name: String, source: &'static str| {
        if !name.is_empty() && seen.insert(name.clone()) {
            out.push((name, source));
        }
    };

    for call in extract_use_repo_calls(root) {
        if call.directive == "use_repo" {
            for entry in call.repos {
                push(entry.local_name, "use_repo");
            }
        }
    }
    for dep in extract_bazel_deps(root) {
        push(dep.repo_name.unwrap_or(dep.name), "bazel_dep");
    }

    let repo_rule_bindings: HashSet<String> = extract_use_extension_calls(root)
        .into_iter()
        .filter(|c| c.is_repo_rule)
        .filter_map(|c| c.binding_name)
        .collect();
    if let Some(module) = ast::Module::cast(root.clone()) {
        for stmt in module.statements() {
            let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
                continue;
            };
            let Some(callee) = call_callee_name(&call) else {
                continue;
            };
            if !repo_rule_bindings.contains(&callee) {
                continue;
            }
            if let Some(args) = call.arguments() {
                if let Some((repo, _)) = string_arg_from_call(&args, usize::MAX, "name") {
                    push(repo, "use_repo_rule");
                }
            }
        }
    }

    out
}

fn find_enclosing_call_arg(
    lit: &ast::LiteralExpr,
) -> Option<(ast::CallExpr, ast::Arguments, Option<String>, Option<usize>)> {
    let parent = lit.syntax().parent()?;
    if let Some(simple) = ast::SimpleArgument::cast(parent.clone()) {
        let args = simple.syntax().parent().and_then(ast::Arguments::cast)?;
        let pos_idx = args
            .arguments()
            .filter_map(|a| match a {
                ast::Argument::Simple(s) => Some(s),
                _ => None,
            })
            .position(|s| s.syntax() == simple.syntax())?;
        let call = args.syntax().parent().and_then(ast::CallExpr::cast)?;
        Some((call, args, None, Some(pos_idx)))
    } else if let Some(kw) = ast::KeywordArgument::cast(parent) {
        let kw_name = kw.name()?.name()?.text().to_string();
        let args = kw.syntax().parent().and_then(ast::Arguments::cast)?;
        let call = args.syntax().parent().and_then(ast::CallExpr::cast)?;
        Some((call, args, Some(kw_name), None))
    } else {
        None
    }
}

pub(crate) fn classify_module_string(
    root: &SyntaxNode,
    lit: &ast::LiteralExpr,
    str_tok: ast::String,
) -> Option<ModuleStringKind> {
    let (call, args, kw_name, pos_idx) = find_enclosing_call_arg(lit)?;
    let callee = call_callee_name(&call)?;
    let kw = kw_name.as_deref();

    match callee.as_str() {
        "bazel_dep" => {
            if kw == Some("name") || (kw.is_none() && pos_idx == Some(0)) {
                Some(ModuleStringKind::BazelDepName { text: str_tok })
            } else if kw == Some("version") || (kw.is_none() && pos_idx == Some(1)) {
                let (module_name, _) = string_arg_from_call(&args, 0, "name")?;
                Some(ModuleStringKind::ModuleVersion {
                    module_name,
                    text: str_tok,
                })
            } else {
                None
            }
        }
        d if OVERRIDE_DIRECTIVES.contains(&d) => {
            if kw == Some("module_name") || (kw.is_none() && pos_idx == Some(0)) {
                Some(ModuleStringKind::OverrideModuleName { text: str_tok })
            } else if d == "single_version_override"
                && (kw == Some("version") || (kw.is_none() && pos_idx == Some(1)))
            {
                let (module_name, _) = string_arg_from_call(&args, 0, "module_name")?;
                Some(ModuleStringKind::ModuleVersion {
                    module_name,
                    text: str_tok,
                })
            } else {
                None
            }
        }
        "include" => {
            if kw == Some("label") || (kw.is_none() && pos_idx == Some(0)) {
                Some(ModuleStringKind::ExtensionBzlFile {
                    is_include: true,
                    text: str_tok,
                })
            } else {
                None
            }
        }
        "use_extension" => {
            if kw == Some("extension_bzl_file") || (kw.is_none() && pos_idx == Some(0)) {
                Some(ModuleStringKind::ExtensionBzlFile {
                    is_include: false,
                    text: str_tok,
                })
            } else if kw == Some("extension_name") || (kw.is_none() && pos_idx == Some(1)) {
                let (bzl_file, _) = string_arg_from_call(&args, 0, "extension_bzl_file")?;
                Some(ModuleStringKind::ExtensionSymbolName {
                    bzl_file,
                    is_repo_rule: false,
                    text: str_tok,
                })
            } else {
                None
            }
        }
        "use_repo_rule" => {
            if kw == Some("repo_rule_bzl_file") || (kw.is_none() && pos_idx == Some(0)) {
                Some(ModuleStringKind::ExtensionBzlFile {
                    is_include: false,
                    text: str_tok,
                })
            } else if kw == Some("repo_rule_name") || (kw.is_none() && pos_idx == Some(1)) {
                let (bzl_file, _) = string_arg_from_call(&args, 0, "repo_rule_bzl_file")?;
                Some(ModuleStringKind::ExtensionSymbolName {
                    bzl_file,
                    is_repo_rule: true,
                    text: str_tok,
                })
            } else {
                None
            }
        }
        "use_repo" | "override_repo" | "inject_repo" => {
            // Skip the first positional argument (the extension proxy).
            if kw.is_none() && pos_idx == Some(0) {
                return None;
            }
            let proxy_name = proxy_name_from_args(&args)?;
            let bindings = extract_use_extension_bindings(root);
            let (bzl_file, ext_name) = bindings.get(&proxy_name)?.clone();
            let mut already_imported = HashSet::new();
            for call in extract_use_repo_calls(root) {
                if call.directive == callee && call.proxy_name == proxy_name {
                    for entry in call.repos {
                        already_imported.insert(entry.original_name);
                    }
                }
            }
            Some(ModuleStringKind::UseRepoName {
                directive: callee,
                proxy_name,
                bzl_file,
                ext_name,
                is_kw_value: kw.is_some(),
                already_imported,
                text: str_tok,
            })
        }
        "register_toolchains" | "register_execution_platforms" => {
            if kw.is_none() {
                Some(ModuleStringKind::ToolchainOrPlatformLabel { text: str_tok })
            } else {
                None
            }
        }
        _ => None,
    }
}
