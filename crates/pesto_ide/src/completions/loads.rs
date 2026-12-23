//! Explicit load paths and symbols, and suggestions that add a load.

use std::collections::HashSet;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::LoadItemCandidateKind;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstToken;

use super::CompletionItem;
use super::CompletionItemKind;
use super::CompletionMode;
use super::CompletionRelevance;
use super::Edit;
use super::InsertReplaceEdit;
use super::format_doc;
use crate::Database;
use crate::FilePosition;

const MAX_AUTO_IMPORT_ITEMS: usize = 500;

impl From<LoadItemCandidateKind> for CompletionItemKind {
    fn from(kind: LoadItemCandidateKind) -> Self {
        match kind {
            LoadItemCandidateKind::Directory => Self::Folder,
            LoadItemCandidateKind::File => Self::File,
        }
    }
}

// A missing listing means no completion for load(), but an empty list for
// MODULE.bazel directives that have already claimed the string context.
pub(super) fn paths(
    db: &Database,
    file_id: FileId,
    text: &ast::String,
    items: &mut Vec<CompletionItem>,
) -> Option<()> {
    let (value, content) = text.value_and_range()?;
    let raw = text.syntax().text();
    let relative = content - text.syntax().text_range().start();
    let source = raw.get(std::ops::Range::<usize>::from(relative))?;
    let delimiter = value.rfind(['/', ':', '@']);
    for candidate in db.list_load_candidates(&value, file_id).ok()?? {
        let start = delimiter.map_or(0, |i| i + usize::from(!candidate.replace_trailing_slash));
        // Work backwards from the closing quote. Escapes in the prefix can
        // change its byte length, while the suffix must be safe to replace.
        let suffix = &value[start..];
        if !source.ends_with(suffix) || suffix.contains(['\n', '\r']) {
            continue;
        }
        let range = TextRange::new(content.end() - TextSize::of(suffix), content.end());
        let mut item = CompletionItem::new(candidate.path, candidate.kind.into());
        if candidate.replace_trailing_slash {
            item.mode = Some(CompletionMode::TextEdit(Edit::InsertReplaceEdit(
                InsertReplaceEdit {
                    new_text: item.label.clone(),
                    insert: range,
                    replace: range,
                },
            )));
            item.filter_text = Some("/".to_string());
        } else {
            item = item.replace_at(Some(range));
        }
        items.push(item);
    }
    Some(())
}

pub(super) fn symbols(
    db: &Database,
    pos: FilePosition,
    load_stmt: &ast::LoadStmt,
    text: &ast::String,
    items: &mut Vec<CompletionItem>,
) -> Option<()> {
    let range = text.content_range()?;
    if !range.contains_inclusive(pos.pos) || text.syntax().text().contains(['\\', '\n', '\r']) {
        return None;
    }
    // Compare exported names, not local aliases. The current item can
    // still be selected when the cursor is inside its full spelling.
    let imported: HashSet<_> = load_stmt
        .items()
        .filter_map(|item| match item {
            ast::LoadItem::Direct(item) => item.name(),
            ast::LoadItem::Aliased(item) => item.name(),
        })
        .filter(|token| token != text.syntax())
        .filter_map(|token| ast::String::cast(token)?.value())
        .collect();
    let sema = Semantics::new(db);
    let file = db.get_file(pos.file_id)?;
    let loaded_file = sema.resolve_load_stmt(file, load_stmt)?;
    let scope = sema.scope_for_module(loaded_file);
    for (name, def) in scope.exports() {
        if imported.contains(name.as_str()) {
            continue;
        }

        if def.is_user_defined() && matches!(def, ScopeDef::Callable(_) | ScopeDef::Variable(_)) {
            items
                .push(CompletionItem::symbol(db, &name, &def, &def.ty(db)).replace_at(Some(range)));
        }
    }
    Some(())
}

fn is_private_auto_import_label(label: &str, same_package_prefix: Option<&str>) -> bool {
    let is_private_seg = label.contains("/private/")
        || label.contains("/internal/")
        || label.contains(":private/")
        || label.contains(":internal/")
        || label.contains("/private:")
        || label.contains("/internal:");
    if !is_private_seg {
        return false;
    }
    if label.starts_with('@') {
        return true;
    }
    if let Some(prefix) = same_package_prefix {
        return !label.starts_with(prefix);
    }
    true
}

pub(super) fn auto_imports(db: &Database, file_id: FileId, items: &mut Vec<CompletionItem>) {
    let Some(file) = db.get_file(file_id) else {
        return;
    };
    if !matches!(
        file.api_context(db),
        APIContext::Build | APIContext::Bzl | APIContext::Scl
    ) {
        return;
    }
    let sema = Semantics::new(db);
    let parse = sema.parse(file);
    let root = parse.syntax(db);
    let source_text = root.text().to_string();

    let in_scope: HashSet<String> = items.iter().map(|item| item.label.clone()).collect();
    let current_label = db.resolve_file_label(file_id);
    let same_package_prefix = current_label
        .as_deref()
        .and_then(|lbl| lbl.split_once(':').map(|(pkg, _)| format!("{pkg}:")));

    let mut file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    file_ids.sort_by_key(|id| id.0);

    let mut seen_pair: HashSet<(String, String)> = HashSet::new();
    let mut added = 0usize;

    for other_id in file_ids {
        if added >= MAX_AUTO_IMPORT_ITEMS {
            break;
        }
        if other_id == file_id {
            continue;
        }
        let Some(other_file) = db.get_file(other_id) else {
            continue;
        };
        if !matches!(
            other_file.api_context(db),
            APIContext::Bzl | APIContext::Scl
        ) {
            continue;
        }
        let Some(label) = db.resolve_file_label(other_id) else {
            continue;
        };
        if is_private_auto_import_label(&label, same_package_prefix.as_deref()) {
            continue;
        }
        for (name, def) in sema.scope_for_module(other_file).exports() {
            if added >= MAX_AUTO_IMPORT_ITEMS {
                break;
            }
            let sym = name.as_str();
            if sym.starts_with('_') || in_scope.contains(sym) {
                continue;
            }
            let key = (sym.to_string(), label.clone());
            if !seen_pair.insert(key) {
                continue;
            }
            let Some(edit) =
                crate::code_actions::make_load_import_edit(&root, &source_text, &label, sym)
            else {
                continue;
            };
            // Generated repositories can re-export hundreds of packages.
            // Listing a candidate should not resolve every transitive load.
            let (kind, documentation) = match &def {
                ScopeDef::Callable(c) => (CompletionItemKind::Function, format_doc(c.doc(db))),
                _ if other_file.is_external(db) => (CompletionItemKind::Variable, None),
                _ => {
                    let ty = def.ty(db);
                    let kind = if ty.is_callable() {
                        CompletionItemKind::Function
                    } else {
                        CompletionItemKind::Variable
                    };
                    (kind, format_doc(ty.doc(db)))
                }
            };
            items.push(CompletionItem {
                detail: Some(format!("Auto-import from {label}")),
                documentation,
                additional_text_edits: vec![edit],
                relevance: CompletionRelevance::AutoImport,
                ..CompletionItem::new(sym, kind)
            });
            added += 1;
        }
    }
}
