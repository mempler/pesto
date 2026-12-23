//! Bazel package, target and source file candidates.

use std::collections::HashSet;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;

use super::CompletionItem;
use super::CompletionItemKind;
use super::CompletionRelevance;
use crate::Database;
use crate::FilePosition;

const MAX_PACKAGE_FILE_DEPTH: usize = 4;
const MAX_PACKAGE_FILES: usize = 256;

// A single character is useful as a prefix. Longer fragments can also
// match a subsequence, so "la" still finds "lib_api" as it does in VS Code.
fn label_match_rank(candidate: &str, typed: &str) -> Option<u16> {
    if candidate.starts_with(typed) {
        return Some(0);
    }
    if candidate
        .get(..typed.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(typed))
    {
        return Some(1);
    }
    typed.chars().nth(1)?;
    let mut chars = candidate.chars();
    typed
        .chars()
        .all(|ch| chars.any(|other| other.eq_ignore_ascii_case(&ch)))
        .then_some(2)
}

// Keep source offsets valid while the user is still typing the closing quote.
// Escapes change decoded lengths, and LSP completion edits must be single-line.
pub(super) fn label_text(text: &ast::String) -> Option<(&str, TextSize)> {
    let raw = text.syntax().text();
    if raw.starts_with('b') || raw.starts_with("rb") || raw.contains(['\\', '\n', '\r']) {
        return None;
    }
    let range = text.content_range()?;
    let relative = range - text.syntax().text_range().start();
    Some((
        raw.get(std::ops::Range::<usize>::from(relative))?,
        range.start(),
    ))
}

pub(super) fn is_label_call(text: &ast::String) -> bool {
    text.syntax()
        .parent_ancestors()
        .find_map(ast::CallExpr::cast)
        .and_then(|call| call.callee())
        .is_some_and(|callee| callee.syntax().text() == "Label")
}

pub(super) fn complete(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
    text: &ast::String,
    items: &mut Vec<CompletionItem>,
) {
    let Some((value, start)) = label_text(text) else {
        return;
    };
    let Some(file) = db.get_file(file_id) else {
        return;
    };
    let edit_label = file.api_context(db) == APIContext::Build || is_label_call(text);
    let before = if edit_label {
        let Some(lit) = text.syntax().parent().and_then(ast::LiteralExpr::cast) else {
            return;
        };
        if pos < start || crate::build_targets::is_non_label_literal(db, file, &lit) {
            return;
        }
        let Some(before) = value.get(..usize::from(pos - start)) else {
            return;
        };
        before
    } else {
        value
    };

    // The cursor may be in a package before an existing :target. Identify
    // the segment from its left delimiter and replace up to its right one.
    let prefix = strip_last_package_or_target(before);
    let relative;
    let (package, directory) = if let Some(dir) = prefix.strip_prefix(':') {
        let Some(pkg) = crate::build_targets::label_package(db, file) else {
            return;
        };
        relative = pkg;
        (Some(relative.as_str()), dir)
    } else if let Some(path) = prefix.strip_prefix("//") {
        match path.split_once(':') {
            Some((pkg, dir)) => (Some(pkg), dir),
            None => (None, path),
        }
    } else {
        return;
    };
    let typed = if edit_label {
        &before[prefix.len()..]
    } else {
        ""
    };
    let rest = &value[before.len()..];
    let suffix = rest.find(['/', ':']).map_or("", |i| &rest[i..]);
    let edit = edit_label.then(|| {
        TextRange::new(
            start + TextSize::of(prefix),
            start + TextSize::of(value) - TextSize::of(suffix),
        )
    });
    let target = package.is_some();
    let mut seen_packages = HashSet::new();
    db.workspace_index
        .for_each_label(db, file_id, package, |pkg, name, declaration| {
            let Some(rest) = (if target { name } else { pkg }).strip_prefix(directory) else {
                return;
            };
            let label = if target {
                let Some(label) = rest.strip_suffix(suffix) else {
                    return;
                };
                label
            } else {
                rest.split('/').next().unwrap_or_default()
            };
            if label.is_empty() || (!target && seen_packages.contains(label)) {
                return;
            }
            let Some(rank) = label_match_rank(label, typed) else {
                return;
            };
            if !target {
                seen_packages.insert(label.to_owned());
            }
            let kind = if target {
                CompletionItemKind::Field
            } else {
                CompletionItemKind::Folder
            };
            let mut item = CompletionItem::new(label, kind).replace_at(edit);
            if edit_label {
                item.detail = Some(if !target {
                    format!("//{directory}{label}")
                } else if let Some(info) = declaration {
                    format!("{} //{pkg}:{name}", info.rule_kind)
                } else {
                    format!("//{pkg}:{name}")
                });
                item.documentation = declaration.and_then(|d| d.leading_doc.clone());
                item.relevance = CompletionRelevance::Ranked(rank);
            }
            items.push(item);
        });
}

fn strip_last_package_or_target(label: &str) -> &str {
    if let Some(index) = label.rfind([':', '/']) {
        &label[..=index]
    } else {
        label
    }
}

pub(super) fn files(
    db: &Database,
    file_id: FileId,
    text: &ast::String,
    items: &mut Vec<CompletionItem>,
) {
    let Some(dir) = db.resolve_package_dir(file_id) else {
        return;
    };
    let range = text.content_range();
    let mut files = Vec::new();
    collect_package_files(&dir, &dir, 0, &mut files);
    files.sort();
    for path in files {
        items.push(CompletionItem {
            detail: Some("package file".to_string()),
            ..CompletionItem::new(path, CompletionItemKind::File).replace_at(range)
        });
    }
}

fn dir_contains_build_file(dir: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_type().is_ok_and(|ft| ft.is_file())
            && entry
                .file_name()
                .to_str()
                .is_some_and(pesto_bazel::is_build_file_name)
    })
}

fn collect_package_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > MAX_PACKAGE_FILE_DEPTH || out.len() >= MAX_PACKAGE_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_PACKAGE_FILES {
            break;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            if !dir_contains_build_file(&path) {
                collect_package_files(root, &path, depth + 1, out);
            }
        } else if ft.is_file()
            && !pesto_bazel::is_build_file_name(name)
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(
                rel.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
    }
}
