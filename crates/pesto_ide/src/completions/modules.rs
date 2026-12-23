//! MODULE.bazel directives, registry versions and repository suggestions.

use std::collections::HashSet;

use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_hir::DisplayWithDb;
use pesto_hir::Semantics;
use pesto_syntax::SyntaxNode;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstToken;

use super::CompletionItem;
use super::CompletionItemKind as Kind;
use super::CompletionMode;
use super::CompletionRelevance;
use super::Edit;
use super::TextEdit;
use super::format_doc;
use super::labels;
use super::loads;
use crate::Database;
use crate::FilePosition;
use crate::bzlmod;
use crate::bzlmod::ModuleStringKind;

pub(super) fn complete(
    db: &Database,
    pos: FilePosition,
    root: &SyntaxNode,
    kind: ModuleStringKind,
    items: &mut Vec<CompletionItem>,
) -> Option<()> {
    match kind {
        ModuleStringKind::BazelDepName { text } => {
            module_names(db, text.content_range(), None, items);
        }
        ModuleStringKind::OverrideModuleName { text } => {
            module_names(
                db,
                text.content_range(),
                Some(bzlmod::extract_declared_module_names(root)),
                items,
            );
        }
        ModuleStringKind::ModuleVersion { module_name, text } => {
            versions(db, &module_name, text.content_range(), items);
        }
        ModuleStringKind::ExtensionBzlFile { is_include, text } => {
            file_labels(db, pos.file_id, root, &text, is_include, items);
        }
        ModuleStringKind::ExtensionSymbolName {
            bzl_file,
            is_repo_rule,
            text,
        } => {
            extension_symbols(
                db,
                pos.file_id,
                &bzl_file,
                is_repo_rule,
                text.content_range(),
                items,
            )?;
        }
        ModuleStringKind::UseRepoName {
            directive,
            proxy_name,
            bzl_file,
            ext_name,
            is_kw_value,
            already_imported,
            text,
        } => {
            let range = text.content_range();
            if directive == "inject_repo" || (directive == "override_repo" && is_kw_value) {
                for (repo, source) in bzlmod::extract_visible_repos(root) {
                    items.push(module(repo, range, 0, source));
                }
            } else {
                let current = text.value().unwrap_or_default();
                let mut seen = already_imported;
                seen.remove(current.as_ref());
                for spec in db
                    .module_registry
                    .extension_generated_repo_specs(&bzl_file, &ext_name)
                {
                    if seen.insert(spec.name.clone()) {
                        let detail = spec
                            .repo_rule_id
                            .as_deref()
                            .and_then(|id| id.split_once('%'))
                            .map_or("generated repo", |(_, rule)| rule);
                        let mut item = module(spec.name, range, 0, detail);
                        item.documentation =
                            spec.repo_rule_id.map(|id| format!("Repo rule: `{id}`"));
                        items.push(item);
                    }
                }
                for (repo, _) in bzlmod::extract_tag_declared_repos(root, &proxy_name) {
                    if seen.insert(repo.clone()) {
                        items.push(module(repo, range, 1, "declared on extension tag"));
                    }
                }
            }
        }
        ModuleStringKind::ToolchainOrPlatformLabel { text } => {
            let value = text.value().unwrap_or_default();
            if value.starts_with("//") || value.starts_with(':') {
                labels::complete(db, pos, &text, items);
            } else if value.starts_with('@') && value.contains("//") {
                let _ = loads::paths(db, pos.file_id, &text, items);
            } else {
                let range = text.content_range();
                for (repo, source) in bzlmod::extract_visible_repos(root) {
                    let rank = u16::from(source != "use_repo");
                    items.push(module(format!("@{repo}//:all"), range, rank, source));
                }
            }
        }
    }
    Some(())
}

fn module(label: String, range: Option<TextRange>, rank: u16, detail: &str) -> CompletionItem {
    CompletionItem {
        detail: Some(detail.to_owned()),
        relevance: CompletionRelevance::Ranked(rank),
        ..CompletionItem::new(label, Kind::Module).replace_at(range)
    }
}

fn module_names(
    db: &Database,
    range: Option<TextRange>,
    declared: Option<Vec<String>>,
    items: &mut Vec<CompletionItem>,
) {
    let mut names = db.module_registry.list_modules();
    let prefer_declared = declared.is_some();
    let declared = declared.unwrap_or_default();
    for name in &declared {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    let declared: HashSet<_> = declared.into_iter().collect();
    for name in names {
        let local = declared.contains(&name);
        let rank = u16::from(prefer_declared && !local);
        let detail = if local {
            "declared in MODULE.bazel"
        } else {
            "BCR module"
        };
        items.push(module(name, range, rank, detail));
    }
}

fn versions(
    db: &Database,
    module_name: &str,
    range: Option<TextRange>,
    items: &mut Vec<CompletionItem>,
) {
    let meta = db.module_registry.module_metadata(module_name, true);
    let resolved = db.module_registry.resolved_version(module_name);
    let latest = meta
        .as_ref()
        .and_then(|m| m.latest_non_yanked_version())
        .map(ToString::to_string);

    let doc = meta.as_ref().map(|m| {
        let mut parts = Vec::new();
        if let Some(hp) = &m.homepage {
            parts.push(format!("Homepage: {hp}"));
        }
        if let Some(repo) = m.repository.first() {
            parts.push(format!("Repository: {repo}"));
        }
        parts.push(format!(
            "Registry: https://registry.bazel.build/modules/{module_name}"
        ));
        parts.join("\n\n")
    });

    if let Some(meta) = meta {
        for (idx, version) in meta.versions.iter().enumerate() {
            let yanked = meta.yank_reason(version);
            let is_latest = latest.as_deref() == Some(version.as_str());
            let is_resolved = resolved
                .as_ref()
                .is_some_and(|r| r.version == version.as_str());
            let mut tags = Vec::new();
            if is_latest {
                tags.push("latest".to_string());
            }
            if is_resolved {
                tags.push("resolved".to_string());
            }
            if let Some(reason) = yanked {
                if reason.is_empty() {
                    tags.push("yanked".to_string());
                } else {
                    tags.push(format!("yanked: {reason}"));
                }
            }
            let rank = if yanked.is_some() {
                10000u16.saturating_add(idx as u16)
            } else {
                idx as u16
            };

            items.push(CompletionItem {
                detail: (!tags.is_empty()).then(|| tags.join(" · ")),
                documentation: doc.clone(),
                relevance: CompletionRelevance::Ranked(rank),
                ..CompletionItem::new(version.clone(), Kind::Constant).replace_at(range)
            });
        }
    } else if let Some(res) = resolved {
        items.push(CompletionItem {
            detail: Some("resolved".to_string()),
            documentation: doc,
            relevance: CompletionRelevance::Ranked(0),
            ..CompletionItem::new(res.version, Kind::Constant).replace_at(range)
        });
    }
}

fn file_labels(
    db: &Database,
    file_id: FileId,
    root: &SyntaxNode,
    text: &ast::String,
    is_include: bool,
    items: &mut Vec<CompletionItem>,
) {
    let value = text.value().unwrap_or_default();
    let range = text.content_range();
    if is_include && value.is_empty() {
        if let Ok(Some(candidates)) = db.list_load_candidates("//", file_id) {
            for candidate in candidates {
                let label = format!("//{}", candidate.path);
                items.push(CompletionItem {
                    relevance: CompletionRelevance::Ranked(0),
                    ..CompletionItem::new(label, candidate.kind.into()).replace_at(range)
                });
            }
        }
        return;
    }
    let repo_prefix = value.starts_with('@') && !value.contains("//");
    if is_include || (!value.is_empty() && !repo_prefix) {
        let _ = loads::paths(db, file_id, text, items);
        return;
    }

    let mut repos = bzlmod::extract_visible_repos(root);
    if let Ok(Some(candidates)) = db.list_load_candidates("@", file_id) {
        let mut seen: HashSet<_> = repos.iter().map(|(repo, _)| repo.clone()).collect();
        for candidate in candidates {
            if seen.insert(candidate.path.clone()) {
                repos.push((candidate.path, "external repo"));
            }
        }
    }
    if value.is_empty() {
        items.push(CompletionItem {
            detail: Some("current workspace".to_string()),
            relevance: CompletionRelevance::Ranked(0),
            ..CompletionItem::new("//", Kind::Folder).replace_at(range)
        });
        for (repo, source) in repos {
            items.push(module(format!("@{repo}//"), range, 1, source));
        }
    } else {
        // A decoded @ can be an escape sequence. Only preserve a literal @.
        let token = text.syntax();
        let after_at = range.filter(|r| {
            let offset = usize::from(r.start() - token.text_range().start());
            token.text().as_bytes().get(offset) == Some(&b'@')
        });
        for (repo, source) in repos {
            let label = format!("@{repo}//");
            let mut item = module(label.clone(), None, 0, source);
            item.filter_text = Some(label);
            if let Some(range) = after_at {
                item.mode = Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                    range: TextRange::new(range.start() + TextSize::from(1), range.end()),
                    new_text: format!("{repo}//"),
                })));
            } else {
                item = item.replace_at(range);
            }
            items.push(item);
        }
    }
}

fn extension_symbols(
    db: &Database,
    file_id: FileId,
    bzl_file: &str,
    is_repo_rule: bool,
    range: Option<TextRange>,
    items: &mut Vec<CompletionItem>,
) -> Option<()> {
    let sema = Semantics::new(db);
    let loaded_file = db.load_file(bzl_file, file_id).ok()??;
    let scope = sema.scope_for_module(loaded_file);
    for (name, def) in scope.exports() {
        if name.as_str().starts_with('_') || !def.is_user_defined() {
            continue;
        }
        let ty = def.ty(db);
        let ty_str = ty.display(db).to_string();
        let is_match = if is_repo_rule {
            ty.is_repository_rule() || ty_str.contains("repository_rule")
        } else {
            ty.is_module_extension() || ty_str.contains("module_extension")
        };
        let mut doc = format_doc(ty.doc(db));
        if !is_repo_rule {
            let tags: Vec<String> = ty
                .fields(db)
                .into_iter()
                .map(|(f, _)| format!("`{}`", f.name(db)))
                .collect();
            if !tags.is_empty() {
                let tags_line = format!("Tags: {}", tags.join(", "));
                doc = Some(match doc {
                    Some(existing) => format!("{existing}\n\n{tags_line}"),
                    None => tags_line,
                });
            }
        }

        items.push(CompletionItem {
            detail: Some(ty_str),
            documentation: doc,
            relevance: CompletionRelevance::Ranked(u16::from(!is_match)),
            ..CompletionItem::new(
                name.to_string(),
                if is_match {
                    Kind::Function
                } else {
                    Kind::Variable
                },
            )
            .replace_at(range)
        });
    }
    Some(())
}

pub(super) fn directive_snippet(name: &str) -> Option<&'static str> {
    Some(match name {
        "bazel_dep" => "bazel_dep(name = \"${1}\", version = \"${2}\")$0",
        "use_extension" => "${1:ext} = use_extension(\"${2}\", \"${3}\")$0",
        "use_repo" => "use_repo(${1:ext}, \"${2}\")$0",
        "single_version_override" => {
            "single_version_override(\n    module_name = \"${1}\",\n    version = \"${2}\",\n)$0"
        }
        "local_path_override" => {
            "local_path_override(\n    module_name = \"${1}\",\n    path = \"${2}\",\n)$0"
        }
        "git_override" => {
            "git_override(\n    module_name = \"${1}\",\n    remote = \"${2}\",\n    commit = \"${3}\",\n)$0"
        }
        "archive_override" => {
            "archive_override(\n    module_name = \"${1}\",\n    urls = [\"${2}\"],\n    integrity = \"${3}\",\n)$0"
        }
        _ => return None,
    })
}
