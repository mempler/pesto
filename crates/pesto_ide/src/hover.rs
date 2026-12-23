use std::fmt::Write;
use std::fs;
use std::path::Path;

use pesto_common::Db as _;
use pesto_hir::DisplayWithDb;
use pesto_hir::Name;
use pesto_hir::Param;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::SyntaxKind::*;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;

use crate::Database;
use crate::FilePosition;
use crate::build_targets;
use crate::bzlmod;
use crate::util::pick_best_token;

mod docs;
pub(crate) mod format;

const MAX_STRUCTURED_ITEMS: usize = 12;

pub struct Markup {
    pub value: String,
}

pub struct Hover {
    pub contents: Markup,
    pub range: Option<TextRange>,
}

impl From<String> for Hover {
    fn from(value: String) -> Self {
        Self {
            contents: Markup { value },
            range: None,
        }
    }
}

pub(crate) fn hover(db: &Database, FilePosition { file_id, pos }: FilePosition) -> Option<Hover> {
    let file = db.get_file(file_id)?;
    match file.api_context(db) {
        pesto_bazel::APIContext::Bazelrc => {
            return crate::bazelrc::hover(db, FilePosition { file_id, pos });
        }
        pesto_bazel::APIContext::Bazeliskrc => {
            return crate::bazeliskrc::hover(db, FilePosition { file_id, pos });
        }
        _ => {}
    }
    let sema = Semantics::new(db);
    let parse = sema.parse(file);
    let token = pick_best_token(parse.syntax(db).token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;

    let make_hover = |value: String, range: TextRange| Hover {
        contents: Markup { value },
        range: Some(range),
    };
    let tok_range = token.text_range();

    // Check for keyword and boolean/None literal hovers first.
    if token.kind().is_keyword() || matches!(token.kind(), TRUE | FALSE | NONE) {
        let text = match token.kind() {
            BREAK => docs::BREAK_DOCS,
            CONTINUE => docs::CONTINUE_DOCS,
            DEF => docs::DEF_DOCS,
            ELIF => docs::ELIF_DOCS,
            ELSE => docs::ELSE_DOCS,
            FOR => docs::FOR_DOCS,
            IF => docs::IF_DOCS,
            IN => docs::IN_DOCS,
            LAMBDA => docs::LAMBDA_DOCS,
            LOAD => docs::LOAD_DOCS,
            NOT => docs::NOT_DOCS,
            AND => docs::AND_DOCS,
            OR => docs::OR_DOCS,
            PASS => docs::PASS_DOCS,
            RETURN => docs::RETURN_DOCS,
            TRUE => docs::TRUE_DOCS,
            FALSE => docs::FALSE_DOCS,
            NONE => docs::NONE_DOCS,
            _ => return None,
        };
        return Some(make_hover(text.trim().to_string(), tok_range));
    }

    // Otherwise, provide hover information for identifiers.
    let parent = token.parent()?;
    if let Some(expr) = ast::NameRef::cast(parent.clone()) {
        let ty = sema.type_of_expr(file, &expr.clone().into())?;
        let name_text = expr.name()?.text().to_string();
        let resolved_def = sema
            .scope_for_expr(file, &expr.clone().into())
            .and_then(|scope| {
                scope
                    .resolve_name(&Name::from_ast_name_ref(expr.clone()))
                    .into_iter()
                    .next()
            });

        if let Some(ScopeDef::Parameter(param)) = resolved_def {
            return Some(make_hover(
                format_param_hover(db, &name_text, &param, &ty),
                tok_range,
            ));
        }

        let (provenance, fallback_doc) = resolve_def_doc_and_provenance(&sema, db, resolved_def);
        let mut text = format_for_name(
            db,
            &name_text,
            &ty,
            fallback_doc.as_deref(),
            provenance.as_deref(),
        );
        if ty.is_module_extension_proxy() {
            let tags: Vec<String> = ty
                .fields(db)
                .into_iter()
                .map(|(f, _)| format!("`{}`", f.name(db)))
                .collect();
            if !tags.is_empty() {
                append_body_separator(&mut text);
                writeln!(text, "**Tags**: {}", tags.join(", ")).ok()?;
            }
        }
        if name_text == "glob"
            && let Some(call) = expr.syntax().parent().and_then(ast::CallExpr::cast)
            && let Some(pkg_dir) = db.resolve_package_dir(file_id)
            && let Some(preview) = format_glob_preview(&pkg_dir, &call)
        {
            append_body_separator(&mut text);
            text.push_str(preview.trim_start());
        }
        return Some(make_hover(text, tok_range));
    } else if let Some(name) = ast::Name::cast(parent.clone()) {
        let parent = name.syntax().parent()?;
        let name_token = name.name()?;
        let name_text = name_token.text();
        if let Some(expr) = ast::DotExpr::cast(parent.clone()) {
            let ty = sema.type_of_expr(file, &expr.expr()?)?;
            let fields = ty.fields(db);
            let (field, field_ty) = fields.into_iter().find_map(|(field, ty)| {
                if field.name(db).as_str() == name_text {
                    Some((field, ty))
                } else {
                    None
                }
            })?;

            // Handle special `def` formatting for methods.
            let mut text = String::from("```python\n");
            if field_ty.is_function() {
                text.push_str("(method) ");
            } else {
                text.push_str("(field) ");
                text.push_str(name_text);
                text.push_str(": ");
            }
            write!(&mut text, "{}", field_ty.display(db)).unwrap();
            text.push_str("\n```\n");

            let doc = field.doc(db);
            if !doc.is_empty() {
                append_doc_section(&mut text, &doc);
            }
            append_bazel_doc_link(&mut text, field_ty.bazel_doc_url(db));

            return Some(make_hover(text, tok_range));
        } else if let Some(stmt) = ast::DefStmt::cast(parent.clone()) {
            let func = sema.callable_for_def(file, stmt.clone())?;
            let mut text = String::from("```python\n(function) ");
            write!(text, "{}\n```\n", func.ty(db).display(db)).ok()?;
            let doc = func
                .doc(db)
                .filter(|d| !d.is_empty())
                .or_else(|| format::extract_leading_comment(stmt.syntax()));
            if let Some(doc) = doc {
                append_doc_section(&mut text, &doc);
            }
            return Some(make_hover(text, tok_range));
        } else if let Some(param) = ast::Parameter::cast(parent.clone()) {
            let (param, ty) = sema.resolve_param(file, &param)?;
            let param_name = param
                .name(db)
                .as_ref()
                .map_or_default(|name| name.as_str().to_string());
            return Some(make_hover(
                format_param_hover(db, &param_name, &param, &ty),
                tok_range,
            ));
        } else if let Some(arg) = ast::Argument::cast(parent) {
            let call = arg
                .syntax()
                .parent()
                .and_then(ast::Arguments::cast)
                .and_then(|args| args.syntax().parent())
                .and_then(ast::CallExpr::cast)?;
            let func = sema.resolve_call_expr(file, &call)?;
            let params = func.params(db);
            if let Some((name, param, ty)) = params.iter().find_map(|(param, ty)| {
                let name = param.name(db)?;
                (name.as_str() == name_text).then_some((name, param, ty))
            }) {
                return Some(make_hover(
                    format_param_hover(db, name.as_str(), param, ty),
                    tok_range,
                ));
            }
            if let Some((name, param, ty)) =
                func.forwarded_kwargs_params(db)
                    .into_iter()
                    .find_map(|(param, ty)| {
                        let name = param.name(db)?;
                        (name.as_str() == name_text).then_some((name, param, ty))
                    })
            {
                let mut text = format_param_hover(db, name.as_str(), &param, &ty);
                append_body_separator(&mut text);
                text.push_str("*Forwarded via `**kwargs`*\n");
                return Some(make_hover(text, tok_range));
            }
            let key_ty = params
                .iter()
                .filter(|(p, _)| p.is_kwargs_dict(db))
                .find_map(|(_, ty)| {
                    ty.known_keys_with_tys(db)?
                        .into_iter()
                        .find(|(k, _)| k == name_text)
                        .map(|(_, v)| v)
                })?;
            return Some(make_hover(
                format!(
                    "```python\n(parameter) {name_text}: {}\n```\n",
                    key_ty.display(db)
                ),
                tok_range,
            ));
        }
    } else if let Some(segment) = ast::PathSegment::cast(parent.clone()) {
        let path_ty = ast::PathType::cast(segment.syntax().parent()?)?;
        let ty = sema.resolve_path_type(file, &path_ty)?;
        let mut text = format!("```python\n(type) {}\n```\n", ty.display(db));
        if let Some(doc) = ty.doc(db).filter(|d| !d.is_empty()) {
            append_doc_section(&mut text, &doc);
        }
        append_structured_type_docs(db, &ty, &mut text);
        append_bazel_doc_link(&mut text, ty.bazel_doc_url(db));
        return Some(make_hover(text, tok_range));
    } else if let Some(load_item) = ast::LoadItem::cast(parent.clone()) {
        let load_item = sema.resolve_load_item(file, &load_item)?;
        let def = sema.def_for_load_item(&load_item)?;
        let provenance = load_item.module_label(db);
        let (_, fallback_doc) = resolve_def_doc_and_provenance(&sema, db, Some(def.clone()));
        return Some(make_hover(
            format_for_name(
                db,
                load_item.name(db).as_str(),
                &def.ty(db),
                fallback_doc.as_deref(),
                provenance.as_deref(),
            ),
            tok_range,
        ));
    } else if let Some(load_module) = ast::LoadModule::cast(parent.clone()) {
        let load_stmt = ast::LoadStmt::cast(load_module.syntax().parent()?)?;
        let loaded_file = sema.resolve_load_stmt(file, &load_stmt)?;
        let parsed = sema.parse(loaded_file);
        let mut text = format!("```python\n(module) {}\n```\n", token.text());
        let doc = parsed
            .tree(db)
            .doc()
            .and_then(|doc| doc.value())
            .map(|s| s.to_string())
            .filter(|d| !d.is_empty())
            .or_else(|| format::extract_file_leading_comment(&parsed.syntax(db)));
        if let Some(doc) = doc {
            append_doc_section(&mut text, &doc);
        }
        let mut exports: Vec<String> = sema
            .scope_for_module(loaded_file)
            .exports()
            .map(|(n, _)| n.to_string())
            .filter(|n| !n.starts_with('_'))
            .collect();
        exports.sort();
        exports.dedup();
        if !exports.is_empty() {
            append_body_separator(&mut text);
            let shown: Vec<String> = exports
                .iter()
                .take(MAX_STRUCTURED_ITEMS)
                .map(|n| format!("`{n}`"))
                .collect();
            let suffix = if exports.len() > MAX_STRUCTURED_ITEMS {
                format!(", _+{} more_", exports.len() - MAX_STRUCTURED_ITEMS)
            } else {
                String::new()
            };
            writeln!(text, "**Exports**: {}{suffix}", shown.join(", ")).ok()?;
        }
        return Some(make_hover(text, tok_range));
    } else if let Some(lit) = ast::LiteralExpr::cast(parent)
        && let ast::LiteralKind::String(str_tok) = lit.kind()
    {
        if bzlmod::is_module_file(db, file_id)
            && let Some(hover) =
                hover_module_bazel(db, file_id, &parse.syntax(db), &lit, str_tok.clone())
        {
            return Some(hover);
        }
        let (target, visibility) =
            build_targets::target_for_literal(db, file, &lit, &str_tok.value()?)?;
        return Some(make_hover(
            format_target_hover(db, &target, visibility.labels().unwrap_or_default()),
            str_tok.syntax().text_range(),
        ));
    }

    None
}

fn format_target_hover(
    db: &Database,
    target: &build_targets::BuildTargetInfo,
    visibility: &[String],
) -> String {
    let package = &target.package;
    let name = &target.name;
    let mut text = format!("```python\n(target) //{package}:{name}\n");
    if target.rule_kind == "exports_files" {
        let _ = writeln!(text, "exports_files([{name:?}])");
    } else {
        let _ = writeln!(text, "{}(name = {name:?})", target.rule_kind);
    }
    text.push_str("```\n");

    if let Some(doc) = &target.leading_doc {
        append_doc_section(&mut text, doc);
    }
    let mut details = String::new();
    // Use the interned file path and current editor text. Resolving a label
    // or reading the file here could touch disk on every mouse movement.
    if let Some(path) = db.loader.file_path(target.file_id)
        && let Some(file) = path.file_name().and_then(std::ffi::OsStr::to_str)
        && let Some(index) = crate::line_index::line_index(db, target.file_id)
    {
        // Virtual loaders can return the BUILD label instead of a disk path.
        let file = file.rsplit(':').next().unwrap_or(file);
        let slash = if package.is_empty() { "" } else { "/" };
        let line = index.line_col(target.name_range.start()).line + 1;
        let _ = writeln!(details, "- **Defined in** `{package}{slash}{file}:{line}`");
    }
    if !visibility.is_empty() {
        details.push_str("- **Visibility** ");
        for (i, label) in visibility.iter().take(MAX_STRUCTURED_ITEMS).enumerate() {
            if i > 0 {
                details.push_str(", ");
            }
            let _ = write!(details, "`{label}`");
        }
        if visibility.len() > MAX_STRUCTURED_ITEMS {
            let _ = write!(
                details,
                " _+{} more_",
                visibility.len() - MAX_STRUCTURED_ITEMS
            );
        }
        if target.visibility == build_targets::Visibility::Default {
            details.push_str(" (package default)");
        }
        details.push('\n');
    }
    match (target.srcs_count, target.deps_count) {
        (Some(srcs), Some(deps)) => {
            let _ = writeln!(details, "- Sources: {srcs} · Dependencies: {deps}");
        }
        (Some(srcs), None) => {
            let _ = writeln!(details, "- Sources: {srcs}");
        }
        (None, Some(deps)) => {
            let _ = writeln!(details, "- Dependencies: {deps}");
        }
        (None, None) => {}
    }
    if !details.is_empty() {
        append_body_separator(&mut text);
        if !text.ends_with("\n\n") {
            text.push('\n');
        }
        text.push_str(&details);
    }
    text
}

fn hover_module_bazel(
    db: &Database,
    file_id: pesto_common::FileId,
    root: &pesto_syntax::SyntaxNode,
    lit: &ast::LiteralExpr,
    str_tok: ast::String,
) -> Option<Hover> {
    let range = str_tok.syntax().text_range();
    let deps = bzlmod::extract_bazel_deps(root);
    let overrides = bzlmod::extract_overrides(root);

    let (mod_name, declared_version) = if let Some(dep) = deps
        .iter()
        .find(|d| d.name_range == range || d.version_range == Some(range))
    {
        (dep.name.clone(), dep.version.clone())
    } else if let Some(ov) = overrides
        .iter()
        .find(|o| o.module_name_range == range || o.version_range == Some(range))
    {
        (ov.module_name.clone(), ov.version.clone())
    } else {
        match bzlmod::classify_module_string(root, lit, str_tok)? {
            bzlmod::ModuleStringKind::BazelDepName { text }
            | bzlmod::ModuleStringKind::OverrideModuleName { text } => {
                (text.value()?.to_string(), None)
            }
            bzlmod::ModuleStringKind::ModuleVersion { module_name, text } => {
                (module_name, text.value().map(|s| s.to_string()))
            }
            bzlmod::ModuleStringKind::ExtensionSymbolName {
                bzl_file,
                is_repo_rule,
                text,
            } => {
                let sym_name = text.value()?.to_string();
                let mut out = String::new();
                let kind = if is_repo_rule {
                    "repository_rule"
                } else {
                    "module_extension"
                };
                if let Ok(Some(loaded)) = db.load_file(&bzl_file, file_id) {
                    let sema = Semantics::new(db);
                    if let Some((_, def)) = sema
                        .scope_for_module(loaded)
                        .exports()
                        .find(|(n, _)| n.as_str() == sym_name)
                    {
                        let ty = def.ty(db);
                        writeln!(
                            out,
                            "```python\n({kind}) {sym_name}: {}\n```",
                            ty.display(db)
                        )
                        .ok()?;
                        if let Some(doc) = ty.doc(db).filter(|d| !d.is_empty()) {
                            append_doc_section(&mut out, &doc);
                        }
                        if !is_repo_rule {
                            let tags: Vec<String> = ty
                                .fields(db)
                                .into_iter()
                                .map(|(f, _)| format!("`{}`", f.name(db)))
                                .collect();
                            if !tags.is_empty() {
                                writeln!(out, "- **Tags**: {}", tags.join(", ")).ok()?;
                            }
                        }
                    }
                }
                if out.is_empty() {
                    writeln!(out, "```python\n({kind}) {sym_name}\n```").ok()?;
                }
                writeln!(out, "- **Defined in**: `{bzl_file}`").ok()?;
                if !is_repo_rule {
                    let repos = db
                        .module_registry
                        .extension_generated_repo_specs(&bzl_file, &sym_name);
                    if !repos.is_empty() {
                        let names: Vec<String> = repos
                            .iter()
                            .take(10)
                            .map(|r| format!("`{}`", r.name))
                            .collect();
                        let suffix = if repos.len() > 10 {
                            format!(", +{} more", repos.len() - 10)
                        } else {
                            String::new()
                        };
                        writeln!(out, "- **Generated repos**: {}{suffix}", names.join(", "))
                            .ok()?;
                    }
                }
                return Some(Hover {
                    contents: Markup { value: out },
                    range: Some(range),
                });
            }
            bzlmod::ModuleStringKind::UseRepoName {
                directive,
                proxy_name,
                bzl_file,
                ext_name,
                is_kw_value,
                text,
                ..
            } => {
                let val = text.value()?.to_string();
                let mut out = String::new();
                writeln!(out, "```python\n(repo) @{val}\n```").ok()?;
                if directive == "inject_repo" || (directive == "override_repo" && is_kw_value) {
                    writeln!(out, "- **Directive**: `{directive}`").ok()?;
                } else {
                    writeln!(out, "- **Extension**: `{bzl_file} % {ext_name}`").ok()?;
                    let specs = db
                        .module_registry
                        .extension_generated_repo_specs(&bzl_file, &ext_name);
                    if let Some(spec) = specs.iter().find(|s| s.name == val) {
                        if let Some(rule_id) = &spec.repo_rule_id {
                            writeln!(out, "- **Repo rule**: `{rule_id}`").ok()?;
                        } else {
                            writeln!(out, "- **Source**: `MODULE.bazel.lock`").ok()?;
                        }
                    } else if bzlmod::extract_tag_declared_repos(root, &proxy_name)
                        .iter()
                        .any(|(n, _)| n == &val)
                    {
                        writeln!(
                            out,
                            "- **Source**: declared on `{proxy_name}` tag in this file"
                        )
                        .ok()?;
                    }
                }
                return Some(Hover {
                    contents: Markup { value: out },
                    range: Some(range),
                });
            }
            _ => return None,
        }
    };

    let meta = db.module_registry.module_metadata(&mod_name, true);
    let resolved = db.module_registry.resolved_version(&mod_name);
    if meta.is_none() && resolved.is_none() {
        return None;
    }

    let mut text = String::new();
    match declared_version.as_deref().filter(|v| !v.is_empty()) {
        Some(ver) => writeln!(text, "```python\n(module) {mod_name} @ {ver}\n```").ok()?,
        None => writeln!(text, "```python\n(module) {mod_name}\n```").ok()?,
    }

    if let Some(res) = &resolved {
        let mut line = format!("- **Resolved version**: `{}`", res.version);
        if declared_version
            .as_deref()
            .is_some_and(|d| !d.is_empty() && d != res.version)
        {
            line.push_str(" (upgraded by MVS)");
        }
        if !res.required_by.is_empty() {
            let parents: Vec<&str> = res.required_by.iter().take(3).map(String::as_str).collect();
            let suffix = if res.required_by.len() > 3 {
                format!(", +{} more", res.required_by.len() - 3)
            } else {
                String::new()
            };
            write!(line, " — required by `{}`{suffix}", parents.join("`, `")).ok()?;
        }
        writeln!(text, "{line}").ok()?;
    }

    if let Some(meta) = &meta {
        if let Some(ver) = declared_version.as_deref().filter(|v| !v.is_empty())
            && let Some(reason) = meta.yank_reason(ver)
        {
            if reason.is_empty() {
                writeln!(text, "- ⚠️ **Yanked** version `{ver}`").ok()?;
            } else {
                writeln!(text, "- ⚠️ **Yanked** version `{ver}`: {reason}").ok()?;
            }
        }
        if let Some(latest) = meta.latest_non_yanked_version() {
            let active = declared_version
                .as_deref()
                .filter(|v| !v.is_empty())
                .or_else(|| resolved.as_ref().map(|r| r.version.as_str()));
            if active == Some(latest) {
                writeln!(text, "- **Latest**: `{latest}` (up to date)").ok()?;
            } else {
                writeln!(text, "- **Latest**: `{latest}`").ok()?;
            }
        }
        if let Some(hp) = &meta.homepage {
            writeln!(text, "- **Homepage**: {hp}").ok()?;
        }
        if let Some(repo) = meta.repository.first() {
            writeln!(text, "- **Repository**: `{repo}`").ok()?;
        }
        writeln!(
            text,
            "- **BCR**: https://registry.bazel.build/modules/{mod_name}"
        )
        .ok()?;
        if !meta.versions.is_empty() {
            let recent: Vec<&str> = meta.versions.iter().take(5).map(String::as_str).collect();
            writeln!(text, "- **Recent versions**: `{}`", recent.join("`, `")).ok()?;
        }
    }

    Some(Hover {
        contents: Markup { value: text },
        range: Some(range),
    })
}

fn append_body_separator(text: &mut String) {
    if !text.contains("\n---\n") {
        text.push_str("\n---\n\n");
    } else if !text.ends_with('\n') {
        text.push('\n');
    }
}

fn append_doc_section(text: &mut String, raw_doc: &str) {
    let formatted = format::format_doc_markdown(raw_doc);
    if !formatted.is_empty() {
        append_body_separator(text);
        text.push_str(&formatted);
        text.push('\n');
    }
}

fn append_bazel_doc_link(text: &mut String, url: Option<String>) {
    if let Some(url) = url {
        append_body_separator(text);
        let _ = writeln!(text, "\n[Bazel documentation]({url})");
    }
}

fn is_constant_name(name: &str) -> bool {
    name.len() > 1
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && name.chars().any(|c| c.is_ascii_uppercase())
}

fn resolve_def_doc_and_provenance(
    sema: &Semantics<'_>,
    db: &Database,
    initial: Option<ScopeDef>,
) -> (Option<String>, Option<String>) {
    let mut provenance: Option<String> = None;
    let mut current = initial;
    for _ in 0..8 {
        match current {
            Some(ScopeDef::LoadItem(item)) => {
                if provenance.is_none() {
                    provenance = item.module_label(db);
                }
                current = sema.def_for_load_item(&item);
            }
            Some(def) => {
                let comment = def.syntax_node_ptr(db).and_then(|in_file| {
                    let root = sema.parse(in_file.file).syntax(db);
                    let node = in_file.value.try_to_node(&root)?;
                    let stmt = format::enclosing_stmt_for_def(&node)?;
                    format::extract_leading_comment(&stmt)
                });
                return (provenance, comment);
            }
            None => break,
        }
    }
    (provenance, None)
}

fn format_param_hover(db: &Database, name: &str, param: &Param, ty: &Type) -> String {
    let kind = if param.is_rule_or_tag_attr() {
        "attribute"
    } else {
        "parameter"
    };
    let mut text = format!("```python\n({kind}) {name}: {}", ty.display(db));
    if let Some(default) = param.default_value(db).filter(|d| !d.is_empty()) {
        let _ = write!(text, " = {default}");
    }
    text.push_str("\n```\n");

    let has_meta = if param.is_rule_or_tag_attr() && param.is_mandatory(db) {
        append_body_separator(&mut text);
        text.push_str("*Required*\n\n");
        true
    } else {
        false
    };
    if let Some(doc) = param.doc(db).filter(|d| !d.is_empty()) {
        if has_meta {
            let formatted = format::format_doc_markdown(&doc);
            if !formatted.is_empty() {
                text.push_str(&formatted);
                text.push('\n');
            }
        } else {
            append_doc_section(&mut text, &doc);
        }
    }
    if param.is_kwargs_dict(db)
        && let Some(keys) = ty.known_keys_with_tys(db)
        && !keys.is_empty()
    {
        append_body_separator(&mut text);
        let _ = writeln!(text, "\n**Keys**\n");
        for (key, val_ty) in keys.iter().take(MAX_STRUCTURED_ITEMS) {
            if val_ty.is_unknown_or_any() {
                let _ = writeln!(text, "- `{key}`");
            } else {
                let _ = writeln!(text, "- `{key}`: `{}`", val_ty.display(db));
            }
        }
        if keys.len() > MAX_STRUCTURED_ITEMS {
            let _ = writeln!(text, "- _…and {} more_", keys.len() - MAX_STRUCTURED_ITEMS);
        }
    }
    text
}

fn append_structured_type_docs(db: &Database, ty: &Type, text: &mut String) {
    if (ty.is_rule() || ty.is_macro() || ty.is_tag()) && !ty.is_function() {
        let mut required = Vec::new();
        let mut optional = Vec::new();
        for (param, param_ty) in ty.params(db) {
            if param.is_args_list(db) || param.is_kwargs_dict(db) {
                continue;
            }
            let Some(name) = param.name(db).filter(|n| !n.is_missing()) else {
                continue;
            };
            let name_str = name.as_str();
            if name_str.is_empty()
                || name_str.starts_with('_')
                || (param.is_common_rule_attr() && name_str != "name")
            {
                continue;
            }
            let entry = (
                name_str.to_string(),
                param_ty.display(db).to_string(),
                param.is_mandatory(db),
                param.default_value(db).filter(|d| !d.is_empty()),
                param.doc(db).filter(|d| !d.is_empty()),
            );
            if entry.2 {
                required.push(entry);
            } else {
                optional.push(entry);
            }
        }
        let all: Vec<_> = required.into_iter().chain(optional).collect();
        if !all.is_empty() {
            append_body_separator(text);
            let _ = writeln!(text, "\n**Attributes**\n");
            for (name, ty_str, is_mandatory, default, doc) in all.iter().take(MAX_STRUCTURED_ITEMS)
            {
                let _ = write!(text, "- `{name}`: `{ty_str}`");
                if *is_mandatory {
                    text.push_str(" *(required)*");
                } else if let Some(def) = default {
                    let _ = write!(text, " = `{def}`");
                }
                if let Some(doc) = doc {
                    let summary = format::first_doc_line(doc);
                    if !summary.is_empty() {
                        let _ = write!(text, " — {summary}");
                    }
                }
                text.push('\n');
            }
            if all.len() > MAX_STRUCTURED_ITEMS {
                let _ = writeln!(text, "- _…and {} more_", all.len() - MAX_STRUCTURED_ITEMS);
            }
        }
    } else if ty.is_provider() {
        let entries: Vec<(String, String, Option<String>)> = if ty.is_provider_constructor() {
            ty.params(db)
                .into_iter()
                .filter_map(|(p, pty)| {
                    let name = p.name(db)?.as_str().to_string();
                    if name.is_empty() {
                        return None;
                    }
                    let ty_str = if pty.is_unknown() {
                        String::new()
                    } else {
                        pty.display(db).to_string()
                    };
                    Some((name, ty_str, p.doc(db).filter(|d| !d.is_empty())))
                })
                .collect()
        } else {
            ty.fields(db)
                .into_iter()
                .map(|(f, fty)| {
                    let doc = f.doc(db);
                    let ty_str = if fty.is_unknown() {
                        String::new()
                    } else {
                        fty.display(db).to_string()
                    };
                    (
                        f.name(db).to_string(),
                        ty_str,
                        (!doc.is_empty()).then_some(doc),
                    )
                })
                .collect()
        };
        if !entries.is_empty() {
            append_body_separator(text);
            let _ = writeln!(text, "\n**Fields**\n");
            for (name, ty_str, doc) in entries.iter().take(MAX_STRUCTURED_ITEMS) {
                if ty_str.is_empty() {
                    let _ = write!(text, "- `{name}`");
                } else {
                    let _ = write!(text, "- `{name}`: `{ty_str}`");
                }
                if let Some(doc) = doc {
                    let summary = format::first_doc_line(doc);
                    if !summary.is_empty() {
                        let _ = write!(text, " — {summary}");
                    }
                }
                text.push('\n');
            }
            if entries.len() > MAX_STRUCTURED_ITEMS {
                let _ = writeln!(
                    text,
                    "- _…and {} more_",
                    entries.len() - MAX_STRUCTURED_ITEMS
                );
            }
        }
    }
}

fn format_for_name(
    db: &Database,
    name: &str,
    ty: &Type,
    fallback_doc: Option<&str>,
    provenance: Option<&str>,
) -> String {
    let mut text = String::from("```python\n");

    let display_ty = ty.display(db).to_string();
    if ty.is_function() {
        let _ = write!(text, "(function) {display_ty}");
    } else {
        let kind = if ty.is_repository_rule() {
            "repository_rule"
        } else if ty.is_rule() {
            "rule"
        } else if ty.is_macro() {
            "macro"
        } else if ty.is_tag() {
            "tag_class"
        } else if ty.is_subrule() {
            "subrule"
        } else if ty.is_aspect() {
            "aspect"
        } else if ty.is_module_extension() {
            "module_extension"
        } else if ty.is_module_extension_proxy() {
            "module_extension_proxy"
        } else if ty.is_provider_constructor() {
            "provider"
        } else if ty.is_builtin_namespace() && name == display_ty {
            "module"
        } else if is_constant_name(name) {
            "constant"
        } else {
            "variable"
        };
        let _ = write!(text, "({kind}) {name}: {display_ty}");
    }
    text.push_str("\n```\n");

    let primary_doc = ty.doc(db).filter(|d| !d.is_empty());
    if let Some(doc) = primary_doc.as_deref().or(fallback_doc) {
        append_doc_section(&mut text, doc);
    }

    append_structured_type_docs(db, ty, &mut text);

    if let Some(label) = provenance {
        append_body_separator(&mut text);
        let _ = writeln!(text, "\n*Loaded from `{label}`*");
    }

    append_bazel_doc_link(&mut text, ty.bazel_doc_url(db));

    text
}

fn string_list_arg(expr: &ast::Expression) -> Option<Vec<String>> {
    let ast::Expression::List(list) = expr else {
        return None;
    };
    let mut out = Vec::new();
    for elem in list.elements() {
        let ast::Expression::Literal(lit) = elem else {
            return None;
        };
        let ast::LiteralKind::String(s) = lit.kind() else {
            return None;
        };
        out.push(s.value()?.to_string());
    }
    Some(out)
}

fn format_glob_preview(pkg_dir: &Path, call: &ast::CallExpr) -> Option<String> {
    let args = call.arguments()?;
    let mut includes: Option<Vec<String>> = None;
    let mut excludes: Vec<String> = Vec::new();
    let mut exclude_directories = true;
    let mut pos_idx = 0usize;

    for arg in args.arguments() {
        match arg {
            ast::Argument::Simple(s) => {
                if pos_idx == 0 {
                    includes = s.expr().and_then(|e| string_list_arg(&e));
                } else if pos_idx == 1
                    && let Some(ex) = s.expr().and_then(|e| string_list_arg(&e))
                {
                    excludes = ex;
                }
                pos_idx += 1;
            }
            ast::Argument::Keyword(kw) => {
                let name = kw.name()?.name()?;
                let expr = kw.expr()?;
                match name.text() {
                    "include" => includes = string_list_arg(&expr),
                    "exclude" => {
                        if let Some(ex) = string_list_arg(&expr) {
                            excludes = ex;
                        }
                    }
                    "exclude_directories" => {
                        if let ast::Expression::Literal(lit) = expr
                            && let ast::LiteralKind::Int(n) = lit.kind()
                        {
                            exclude_directories = n.value().unwrap_or(1) != 0;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let includes = includes?;
    let (count, samples) =
        evaluate_glob_preview(pkg_dir, &includes, &excludes, exclude_directories)?;
    let mut out = format!("\n**Matched files ({count}):**\n");
    if samples.is_empty() {
        out.push_str("_(none)_\n");
    } else {
        for sample in &samples {
            writeln!(out, "- `{sample}`").ok()?;
        }
        if count > samples.len() {
            writeln!(out, "- _...and {} more_", count - samples.len()).ok()?;
        }
    }
    Some(out)
}

fn glob_match_segments(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            glob_match_segments(&pat[1..], path)
                || (!path.is_empty() && glob_match_segments(pat, &path[1..]))
        }
        (Some(p), Some(s)) => segment_match(p, s) && glob_match_segments(&pat[1..], &path[1..]),
        _ => false,
    }
}

fn segment_match(pat: &str, text: &str) -> bool {
    let p = pat.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    glob_match_segments(&pat_segs, &path_segs)
}

pub(crate) fn evaluate_glob_preview(
    pkg_dir: &Path,
    includes: &[String],
    excludes: &[String],
    exclude_directories: bool,
) -> Option<(usize, Vec<String>)> {
    const MAX_ENTRIES: usize = 5_000;
    if !pkg_dir.is_dir() {
        return None;
    }
    let mut stack = vec![pkg_dir.to_path_buf()];
    let mut visited = 0usize;
    let mut matches = Vec::new();

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                break;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(pkg_dir) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if ft.is_dir() {
                if path.join("BUILD").is_file() || path.join("BUILD.bazel").is_file() {
                    continue;
                }
                if !exclude_directories
                    && includes.iter().any(|p| glob_matches(p, &rel_str))
                    && !excludes.iter().any(|p| glob_matches(p, &rel_str))
                {
                    matches.push(rel_str);
                }
                stack.push(path);
            } else if ft.is_file()
                && includes.iter().any(|p| glob_matches(p, &rel_str))
                && !excludes.iter().any(|p| glob_matches(p, &rel_str))
            {
                matches.push(rel_str);
            }
        }
    }

    matches.sort();
    let count = matches.len();
    matches.truncate(10);
    Some((count, matches))
}

#[cfg(test)]
mod tests {
    use expect_test::Expect;
    use expect_test::expect;

    use crate::Analysis;
    use crate::FilePosition;

    fn check_hover(fixture: &str, expect: Expect) {
        let (analysis, fixture) = Analysis::from_single_file_fixture(fixture);
        let hover = analysis
            .snapshot()
            .hover(
                fixture
                    .cursor_pos
                    .map(|(file_id, pos)| FilePosition { file_id, pos })
                    .unwrap(),
            )
            .unwrap()
            .unwrap();

        expect.assert_eq(&hover.contents.value);
    }

    #[test]
    fn check_label_hover() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        let lib = fixture.add_file_with_options(
            &mut analysis.db,
            "//lib:BUILD.bazel",
            r#"
# Core library target.
rust_library(
    name = "core",
    srcs = ["a.rs", "b.rs"],
    deps = [":helper"],
    visibility = ["//visibility:public"],
)
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "//app:BUILD.bazel",
            r#"
rust_binary(
    name = "app",
    deps = ["//lib:$0core"],
)
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
        assert!(hover.contents.value.contains("(target) //lib:core"));
        assert!(
            hover
                .contents
                .value
                .contains("rust_library(name = \"core\")")
        );
        assert!(hover.contents.value.contains("//visibility:public"));
        assert!(hover.contents.value.contains("Sources: 2"));
        assert!(hover.contents.value.contains("Dependencies: 1"));
        assert!(hover.contents.value.contains("Core library target."));

        // The loader still holds the old file. The editor's version must win
        // for the definition, documentation and one-based source line.
        let mut change = crate::Change::default();
        change.update_file(
            lib,
            "# Updated locally.\nfilegroup(name = \"core\")\n".into(),
        );
        analysis.apply_change(change);
        let text = analysis
            .snapshot()
            .hover(pos)
            .unwrap()
            .unwrap()
            .contents
            .value;
        assert!(text.contains("filegroup(name = \"core\")"), "{text}");
        assert!(text.contains("Updated locally."), "{text}");
        assert!(text.contains("lib/BUILD.bazel:2"), "{text}");
        assert!(!text.contains("Core library target.") && !text.contains("Visibility"));

        let mut change = crate::Change::default();
        change.remove_file(lib);
        analysis.apply_change(change);
        assert!(analysis.snapshot().hover(pos).unwrap().is_none());
    }

    fn build_hover(path: &str, source: &str) -> Option<super::Hover> {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            path,
            source,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        analysis
            .snapshot()
            .hover(FilePosition { file_id, pos })
            .unwrap()
    }

    #[test]
    fn build_target_hover_on_declaration_and_local_inputs() {
        let source = r#"package(default_visibility = ["//visibility:public"])
# Shared helpers.
cc_library(
    name = "core",
    srcs = ["core.cc"],
    deps = [],
)
cc_binary(name = "app", deps = ["core"])
cc_binary(name = "cli", deps = select({"//conditions:default": [":core"]}))
"#;
        let mut declaration = None;
        for (start, _) in source.match_indices("core\"") {
            let mut marked = source.to_owned();
            marked.insert_str(start + 1, "$0");
            let hover = build_hover("//pkg:BUILD.bazel", &marked)
                .unwrap_or_else(|| panic!("Missing target hover in {marked}"));
            let range = hover.range.unwrap();
            let literal = &source[usize::from(range.start())..usize::from(range.end())];
            assert!(matches!(literal, "\"core\"" | "\":core\""), "{literal}");
            let text = hover.contents.value;
            for detail in [
                "(target) //pkg:core",
                "cc_library(name = \"core\")",
                "Shared helpers.",
                "pkg/BUILD.bazel:4",
                "//visibility:public",
                "package default",
                "Sources: 1",
                "Dependencies: 0",
            ] {
                assert!(text.contains(detail), "Expected {detail} in {text}");
            }
            if let Some(expected) = &declaration {
                assert_eq!(expected, &text);
            } else {
                declaration = Some(text);
            }
        }
    }

    #[test]
    fn build_target_hover_for_exported_file_at_repository_root() {
        let hover = build_hover(
            "//:BUILD",
            "# Project notes.\nexports_files([\"READ$0ME.md\"])\n",
        )
        .unwrap();
        let text = hover.contents.value;
        assert!(text.contains("(target) //:README.md"), "{text}");
        assert!(text.contains("exports_files([\"README.md\"])"), "{text}");
        assert!(text.contains("BUILD:2"), "{text}");
        assert!(text.contains("//visibility:public"), "{text}");
        assert!(text.contains("Project notes."), "{text}");
    }

    #[test]
    fn build_target_hover_does_not_inherit_visibility_over_a_computed_value() {
        let hover = build_hover(
            "//pkg:BUILD",
            r#"package(default_visibility = ["//visibility:public"])
filegroup(name = "core", visibility = TEAM)
alias(name = "api", actual = ":co$0re")
"#,
        )
        .unwrap();
        let text = hover.contents.value;
        assert!(text.contains("(target) //pkg:core"), "{text}");
        assert!(
            !text.contains("Visibility") && !text.contains("//visibility:public"),
            "{text}"
        );
    }

    #[test]
    fn build_target_hover_skips_unrelated_strings_and_missing_targets() {
        for argument in [
            r#"tags = [":co$0re"]"#,
            r#"args = ["//pkg:co$0re"]"#,
            r#"deps = [":co$0re" + suffix]"#,
            r#"deps = ["//unloaded:co$0re"]"#,
        ] {
            let source =
                format!("cc_library(name = \"core\")\ncc_binary(name = \"app\", {argument})\n");
            assert!(build_hover("//pkg:BUILD", &source).is_none(), "{source}");
        }
    }

    #[test]
    fn check_glob_matcher_and_preview() {
        assert!(super::glob_matches("*.rs", "main.rs"));
        assert!(!super::glob_matches("*.rs", "sub/main.rs"));
        assert!(super::glob_matches("**/*.rs", "main.rs"));
        assert!(super::glob_matches("**/*.rs", "a/b/main.rs"));
        assert!(super::glob_matches("src/?.rs", "src/a.rs"));

        let base = std::env::var_os("TEST_TMPDIR")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
        let dir = base.join(format!("pesto_glob_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("subpkg")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        std::fs::write(dir.join("src/a_test.rs"), "").unwrap();
        std::fs::write(dir.join("subpkg/BUILD.bazel"), "").unwrap();
        std::fs::write(dir.join("subpkg/ignored.rs"), "").unwrap();

        let (count, samples) = super::evaluate_glob_preview(
            &dir,
            &["**/*.rs".to_string()],
            &["**/*_test.rs".to_string()],
            true,
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(count, 1);
        assert_eq!(samples, vec!["src/a.rs"]);
    }

    #[test]
    fn check_stardoc_multiline_typed_param_doc() {
        check_hover(
            r#"
def my_fn(target_name):
    """Summary.

    Args:
        target_name (string): The name of the target,
            spanning two lines.

    Returns:
        None.
    """
    return target$0_name
"#,
            expect![[r#"
                ```python
                (parameter) target_name: string
                ```

                ---

                The name of the target, spanning two lines.
            "#]],
        );
        // Also verify param declaration hover surfaces the parsed Stardoc description.
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
def my_fn(target$0_name):
    """Summary.

    Args:
        target_name (string): The name of the target,
            spanning two lines.

    Returns:
        None.
    """
    return target_name
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
        assert!(
            hover
                .contents
                .value
                .contains("The name of the target, spanning two lines."),
            "got:\n{}",
            hover.contents.value
        );
    }

    #[test]
    fn check_variable() {
        check_hover(
            r#"
a$0bc = 123
"#,
            expect![[r#"
                ```python
                (variable) abc: Literal[123]
                ```
            "#]],
        );
    }

    #[test]
    fn check_def_stmt() {
        check_hover(
            r#"
def f$0oo(x, y):
    """Doc string"""
    pass
"#,
            expect![[r#"
                ```python
                (function) def foo(x, y) -> None
                ```

                ---

                Doc string
            "#]],
        );
    }

    #[test]
    fn check_call_expr() {
        check_hover(
            r#"
def foo(x, y):
    """Doc string"""
    pass

f$0oo(1, 2)
"#,
            expect![[r#"
                ```python
                (function) def foo(x: int, y: int) -> None
                ```

                ---

                Doc string
            "#]],
        );
    }

    #[test]
    fn check_type() {
        check_hover(
            r#"
x = 1 # type: i$0nt
"#,
            expect![[r#"
                ```python
                (type) int
                ```
            "#]],
        );
    }

    #[test]
    fn check_param() {
        check_hover(
            r#"
def foo(a$0bc):
    """
    Args:
        abc: Easy as 123!
    """
    pass
"#,
            expect![[r#"
                ```python
                (parameter) abc: Unknown
                ```

                ---

                Easy as 123!
            "#]],
        );
    }

    #[test]
    fn check_arg() {
        check_hover(
            r#"
def foo(abc):
    """
    Args:
        abc: Easy as 123!
    """
    pass

foo(a$0bc = 123)
"#,
            expect![[r#"
                ```python
                (parameter) abc: int
                ```

                ---

                Easy as 123!
            "#]],
        );
    }

    #[test]
    fn check_field() {
        check_hover(
            r#"
foo = struct(bar = 123)
foo.b$0ar
"#,
            expect![[r#"
                ```python
                (field) bar: Literal[123]
                ```
            "#]],
        );
    }

    #[test]
    fn check_method() {
        check_hover(
            r#"
def bar():
    pass

foo = struct(bar = bar)
foo.b$0ar
"#,
            expect![[r#"
                ```python
                (method) def bar() -> None
                ```
            "#]],
        );
    }

    #[test]
    fn check_provider_doc() {
        check_hover(
            r#"
Foo$0Info = provider(doc = "The foo provider")
"#,
            expect![[r#"
                ```python
                (provider) FooInfo: Provider[FooInfo]
                ```

                ---

                The foo provider
            "#]],
        );
    }

    #[test]
    fn check_provider_field_doc() {
        check_hover(
            r#"
FooInfo = provider(
    doc = "The foo provider",
    fields = {
        "bar": "The bar field",
    },
)

foo = FooInfo(bar = "bar")
foo.b$0ar
"#,
            expect![[r#"
                ```python
                (field) bar: string
                ```

                ---

                The bar field
            "#]],
        );
    }

    #[test]
    fn check_rule_attr() {
        check_hover(
            r#"
foo = rule(
    attrs = {
        "bar": attr.string(doc = "The bar attr"),
    },
)

foo(
    name = "foo",
    b$0ar = "bar",
)
"#,
            expect![[r#"
                ```python
                (attribute) bar: string
                ```

                ---

                The bar attr
            "#]],
        );
    }

    #[test]
    fn check_module_bazel_hover() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use pesto_bazel::bzlmod::ModuleMetadata;
        use pesto_bazel::bzlmod::ResolvedModuleVersion;

        let (mut analysis, loader) = Analysis::new_for_test();
        analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
            metadata: HashMap::from([(
                "rules_rust".to_string(),
                ModuleMetadata {
                    name: "rules_rust".to_string(),
                    homepage: Some("https://github.com/bazelbuild/rules_rust".to_string()),
                    repository: vec!["github:bazelbuild/rules_rust".to_string()],
                    versions: vec!["0.76.0".to_string(), "0.74.0".to_string()],
                    yanked_versions: HashMap::from([(
                        "0.74.0".to_string(),
                        "use 0.76.0".to_string(),
                    )]),
                },
            )]),
            resolved: HashMap::from([(
                "rules_rust".to_string(),
                ResolvedModuleVersion {
                    version: "0.76.0".to_string(),
                    is_direct: true,
                    required_by: vec!["other@1.0.0".to_string()],
                },
            )]),
            ..Default::default()
        }));

        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            r#"bazel_dep(name = "rules_$0rust", version = "0.74.0")"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let hover = analysis
            .snapshot()
            .hover(FilePosition { file_id, pos })
            .unwrap()
            .expect("expected hover");
        assert!(hover.contents.value.contains("rules_rust @ 0.74.0"));
        assert!(hover.contents.value.contains("upgraded by MVS"));
        assert!(hover.contents.value.contains("Yanked"));
        assert!(hover.contents.value.contains("0.76.0"));
    }

    #[test]
    fn check_use_extension_and_use_repo_hover() {
        use std::collections::HashMap;
        use std::sync::Arc;

        let (mut analysis, loader) = Analysis::new_for_test();
        analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
            ext_repos: HashMap::from([(
                (
                    "@rules_rust//rust:extensions.bzl".to_string(),
                    "rust".to_string(),
                ),
                vec!["rust_toolchains".to_string()],
            )]),
            ..Default::default()
        }));

        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "ru$0st")
use_repo(rust, "rust_toolchains")
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let hover = analysis
            .snapshot()
            .hover(FilePosition { file_id, pos })
            .unwrap()
            .expect("expected use_extension hover");
        assert!(hover.contents.value.contains("rust_toolchains"));

        let mut fixture2 = pesto_hir::Fixture::new(&mut analysis.db);
        fixture2.add_file_with_options(
            &mut analysis.db,
            "//:ur.MODULE.bazel",
            r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(rust, "rust_$0toolchains")
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture2);
        let (file_id2, pos2) = fixture2.cursor_pos.unwrap();
        let hover2 = analysis
            .snapshot()
            .hover(FilePosition {
                file_id: file_id2,
                pos: pos2,
            })
            .unwrap()
            .expect("expected use_repo hover");
        assert!(hover2.contents.value.contains("(repo) @rust_toolchains"));
        assert!(
            hover2
                .contents
                .value
                .contains("@rules_rust//rust:extensions.bzl % rust")
        );
    }

    #[test]
    fn check_inferred_function_hover() {
        check_hover(
            r#"
def gr$0eet(name, prefix = "hi", flag = None, **kwargs):
    """Greets a target."""
    if flag == None:
        flag = False
    return prefix + name
"#,
            expect![[r#"
                ```python
                (function) def greet(name: string, prefix: string = "hi", flag: bool | None = None, **kwargs) -> string
                ```

                ---

                Greets a target.
            "#]],
        );
    }

    #[test]
    fn check_stardoc_sections_formatting() {
        let formatted = super::format::format_doc_markdown(
            r#"
            Builds a thing.

            Args:
                name (string): Target name,
                    must be unique.
                count: Number of items.

            Returns:
                File: The generated output.

            Raises:
                ValueError: When count is negative.

            Note:
                Keep this fast.

            Deprecated:
                Use new_thing instead.
            "#,
        );
        assert!(formatted.contains("**Parameters**"), "{formatted}");
        assert!(
            formatted.contains("- `name` (*string*): Target name, must be unique."),
            "{formatted}"
        );
        assert!(
            formatted.contains("- `count`: Number of items."),
            "{formatted}"
        );
        assert!(formatted.contains("**Returns**"), "{formatted}");
        assert!(
            formatted.contains("- *File*: The generated output."),
            "{formatted}"
        );
        assert!(formatted.contains("**Raises**"), "{formatted}");
        assert!(
            formatted.contains("- `ValueError`: When count is negative."),
            "{formatted}"
        );
        assert!(
            formatted.contains("> **Note:**\n> Keep this fast."),
            "{formatted}"
        );
        assert!(
            formatted.contains("> **Deprecated:**\n> Use new_thing instead."),
            "{formatted}"
        );
    }

    #[test]
    fn check_leading_and_trailing_comment_docs() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
# Maximum retry count.
# buildifier: disable=unsorted
MAX_RETRIES = 3
x = MAX_$0RETRIES
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
        assert!(hover.contents.value.contains("(constant) MAX_RETRIES"));
        assert!(
            hover.contents.value.contains("Maximum retry count."),
            "{}",
            hover.contents.value
        );
        assert!(!hover.contents.value.contains("buildifier:"));
        assert!(hover.range.is_some());

        let (analysis2, fixture2) = Analysis::from_single_file_fixture(
            r#"
TIMEOUT_SECS = 60  # Request timeout in seconds.
y = TIMEOUT_$0SECS
"#,
        );
        let pos2 = fixture2
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover2 = analysis2.snapshot().hover(pos2).unwrap().unwrap();
        assert!(
            hover2
                .contents
                .value
                .contains("Request timeout in seconds."),
            "{}",
            hover2.contents.value
        );
    }

    #[test]
    fn check_rule_and_provider_structured_hover() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
my_rule = rule(
    doc = "Creates a widget.",
    attrs = {
        "src": attr.string(mandatory = True, doc = "Input file."),
        "size": attr.int(default = 16, doc = "Size in bytes."),
        "_tool": attr.string(doc = "Private tool."),
    },
)

my_$0rule(name = "w", src = "a.txt")
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
        let v = &hover.contents.value;
        assert!(v.contains("(rule) my_rule"), "{v}");
        assert!(v.contains("Creates a widget."), "{v}");
        assert!(v.contains("**Attributes**"), "{v}");
        assert!(v.contains("`src`"), "{v}");
        assert!(v.contains("*(required)*"), "{v}");
        assert!(v.contains("Input file."), "{v}");
        assert!(v.contains("`size`"), "{v}");
        assert!(v.contains("Size in bytes."), "{v}");
        assert!(!v.contains("`_tool`"), "{v}");

        let (analysis2, fixture2) = Analysis::from_single_file_fixture(
            r#"
MyInfo = provider(
    doc = "Widget info.",
    fields = {
        "out": "Output file.",
        "count": "Item count.",
    },
)

My$0Info(out = None, count = 1)
"#,
        );
        let pos2 = fixture2
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover2 = analysis2.snapshot().hover(pos2).unwrap().unwrap();
        let v2 = &hover2.contents.value;
        assert!(v2.contains("(provider) MyInfo"), "{v2}");
        assert!(v2.contains("Widget info."), "{v2}");
        assert!(v2.contains("**Fields**"), "{v2}");
        assert!(v2.contains("`out` — Output file."), "{v2}");
        assert!(v2.contains("`count` — Item count."), "{v2}");
    }

    #[test]
    fn check_keyword_and_literal_hover() {
        for (src, needle) in [
            (
                "def f(x):\n    if x:\n        pass\n    el$0if x:\n        pass",
                "elif",
            ),
            ("x = 1 if Tr$0ue else 2", "True: bool"),
            ("x = No$0ne", "None: NoneType"),
            ("f = lam$0bda x: x + 1", "lambda"),
            ("x = True a$0nd False", "and"),
        ] {
            let (analysis, fixture) = Analysis::from_single_file_fixture(src);
            let pos = fixture
                .cursor_pos
                .map(|(file_id, pos)| FilePosition { file_id, pos })
                .unwrap();
            let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
            assert!(
                hover.contents.value.contains(needle),
                "expected {needle:?} in:\n{}",
                hover.contents.value
            );
            assert!(hover.range.is_some());
        }
    }

    #[test]
    fn check_module_hover_with_exports_and_provenance() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//:helpers.bzl",
            r#"
# Helper utilities for builds.

def public_fn():
    pass

def _internal_fn():
    pass
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: false,
            },
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "//:main.bzl",
            r#"
load("//:hel$0pers.bzl", "public_fn")
public_fn()
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover = analysis.snapshot().hover(pos).unwrap().unwrap();
        let v = &hover.contents.value;
        assert!(v.contains("Helper utilities for builds."), "{v}");
        assert!(v.contains("**Exports**"), "{v}");
        assert!(v.contains("`public_fn`"), "{v}");
        assert!(!v.contains("`_internal_fn`"), "{v}");

        let mut fixture2 = pesto_hir::Fixture::new(&mut analysis.db);
        fixture2.add_file_with_options(
            &mut analysis.db,
            "//:caller.bzl",
            r#"
load("//:helpers.bzl", "public_fn")
pub$0lic_fn()
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture2);
        let pos2 = fixture2
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let hover2 = analysis.snapshot().hover(pos2).unwrap().unwrap();
        assert!(
            hover2
                .contents
                .value
                .contains("*Loaded from `//:helpers.bzl`*"),
            "{}",
            hover2.contents.value
        );
    }
}
