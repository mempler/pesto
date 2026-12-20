use starpls_bazel::bzlmod::compare_bzlmod_versions;
use starpls_common::line_index;
use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_hir::DisplayWithDb;
use starpls_hir::Semantics;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::SyntaxNode;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;
use starpls_syntax::T;

use crate::bzlmod;
use crate::completions::TextEdit;
use crate::diagnostics::diagnostics;
use crate::Database;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeActionKind {
    QuickFix,
    SourceOrganizeImports,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeAction {
    pub title: String,
    pub kind: CodeActionKind,
    pub edits: Vec<(FileId, Vec<TextEdit>)>,
}

fn ranges_overlap(a: TextRange, b: TextRange) -> bool {
    a.start() <= b.end() && b.start() <= a.end()
}

pub(crate) fn make_load_import_edit(
    root: &SyntaxNode,
    source: &str,
    label: &str,
    symbol: &str,
) -> Option<TextEdit> {
    make_load_import_action_edit(root, source, label, symbol).map(|(_, edit)| edit)
}

fn make_load_import_action_edit(
    root: &SyntaxNode,
    source: &str,
    label: &str,
    symbol: &str,
) -> Option<(String, TextEdit)> {
    let mut last_load_end: Option<TextSize> = None;
    let mut existing_load: Option<ast::LoadStmt> = None;
    if let Some(module) = ast::Module::cast(root.clone()) {
        for stmt in module.statements() {
            if let ast::Statement::Load(load_stmt) = stmt {
                let r = load_stmt.syntax().text_range();
                last_load_end = Some(r.end());
                if let Some(load_label) = load_stmt
                    .module()
                    .and_then(|m| m.name())
                    .and_then(ast::String::cast)
                    .and_then(|s| s.value())
                {
                    if load_label.as_ref() == label {
                        existing_load = Some(load_stmt);
                    }
                }
            }
        }
    }

    if let Some(existing_load) = existing_load {
        let already_loaded = existing_load
            .items()
            .any(|item| load_item_sort_key(&item) == symbol);
        if already_loaded {
            return None;
        }
        let last_item = existing_load.items().last()?;
        let insert_pos = last_item.syntax().text_range().end();
        Some((
            format!("Add \"{}\" to load(\"{}\")", symbol, label),
            TextEdit {
                range: TextRange::new(insert_pos, insert_pos),
                new_text: format!(", \"{}\"", symbol),
            },
        ))
    } else {
        let (insert_pos, new_text) = match last_load_end {
            Some(end) => {
                let mut pos: usize = end.into();
                if source.as_bytes().get(pos) == Some(&b'\r') {
                    pos += 1;
                }
                if source.as_bytes().get(pos) == Some(&b'\n') {
                    pos += 1;
                }
                (
                    TextSize::from(pos as u32),
                    format!("load(\"{}\", \"{}\")\n", label, symbol),
                )
            }
            None => (
                TextSize::from(0),
                format!("load(\"{}\", \"{}\")\n", label, symbol),
            ),
        };
        Some((
            format!("Import \"{}\" from \"{}\"", symbol, label),
            TextEdit {
                range: TextRange::new(insert_pos, insert_pos),
                new_text,
            },
        ))
    }
}

fn parse_unused_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix('"')?;
    rest.strip_suffix("\" is not accessed")
}

fn parse_undefined_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix('"')?;
    rest.strip_suffix("\" is not defined")
}

fn parse_duplicate_entry(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("Duplicate entry \"")?;
    let (val, _) = rest.split_once("\" in \"")?;
    Some(val)
}

const SORTABLE_LIST_ATTRS: &[&str] = &["deps", "srcs", "visibility", "data", "hdrs", "exports"];

fn remove_list_elem_edit(list: &ast::ListExpr, target_range: TextRange) -> Option<TextEdit> {
    let elems: Vec<ast::Expression> = list.elements().collect();
    if elems.len() < 2 {
        return None;
    }
    let idx = elems
        .iter()
        .position(|e| e.syntax().text_range() == target_range)?;
    if idx + 1 < elems.len() {
        let start = elems[idx].syntax().text_range().start();
        let next_start = elems[idx + 1].syntax().text_range().start();
        Some(TextEdit {
            range: TextRange::new(start, next_start),
            new_text: String::new(),
        })
    } else {
        let prev_end = elems[idx - 1].syntax().text_range().end();
        let end = elems[idx].syntax().text_range().end();
        Some(TextEdit {
            range: TextRange::new(prev_end, end),
            new_text: String::new(),
        })
    }
}

fn parse_missing_attrs(message: &str) -> Option<Vec<&str>> {
    let rest = message.strip_prefix("Argument missing for attribute(s) ")?;
    let mut attrs = Vec::new();
    for part in rest.split(", ") {
        let name = part.strip_prefix('"')?.strip_suffix('"')?;
        attrs.push(name);
    }
    if attrs.is_empty() {
        None
    } else {
        Some(attrs)
    }
}

fn stub_value_for_type(ty_str: &str) -> &'static str {
    if ty_str == "bool" {
        "False"
    } else if ty_str == "int" {
        "0"
    } else if ty_str.starts_with("list[") || ty_str == "list" {
        "[]"
    } else if ty_str.starts_with("dict[") || ty_str == "dict" {
        "{}"
    } else {
        "\"\""
    }
}

fn load_item_sort_key(item: &ast::LoadItem) -> String {
    match item {
        ast::LoadItem::Direct(d) => d
            .name()
            .and_then(ast::String::cast)
            .and_then(|s| s.value())
            .map(|v| v.to_string())
            .unwrap_or_default(),
        ast::LoadItem::Aliased(a) => a
            .alias()
            .and_then(|n| n.name())
            .map(|t| t.text().to_string())
            .unwrap_or_default(),
    }
}

fn remove_load_item_edit(
    source: &str,
    load_stmt: &ast::LoadStmt,
    target_item: &ast::LoadItem,
) -> Option<TextEdit> {
    let items: Vec<ast::LoadItem> = load_stmt.items().collect();
    if items.len() == 1 {
        let stmt_range = load_stmt.syntax().text_range();
        let mut end: usize = stmt_range.end().into();
        if source.as_bytes().get(end) == Some(&b'\r') {
            end += 1;
        }
        if source.as_bytes().get(end) == Some(&b'\n') {
            end += 1;
        }
        return Some(TextEdit {
            range: TextRange::new(stmt_range.start(), TextSize::from(end as u32)),
            new_text: String::new(),
        });
    }

    let idx = items
        .iter()
        .position(|i| i.syntax() == target_item.syntax())?;
    let item_range = target_item.syntax().text_range();
    let item_start: usize = item_range.start().into();
    let item_end: usize = item_range.end().into();

    if idx + 1 < items.len() {
        // Delete from this item's start through the next item's start.
        let next_start: usize = items[idx + 1].syntax().text_range().start().into();
        Some(TextEdit {
            range: TextRange::new(
                TextSize::from(item_start as u32),
                TextSize::from(next_start as u32),
            ),
            new_text: String::new(),
        })
    } else {
        // Last item: delete from previous item's end through this item's end.
        let prev_end: usize = items[idx - 1].syntax().text_range().end().into();
        Some(TextEdit {
            range: TextRange::new(
                TextSize::from(prev_end as u32),
                TextSize::from(item_end as u32),
            ),
            new_text: String::new(),
        })
    }
}

fn find_load_item_at_range(
    root: &SyntaxNode,
    range: TextRange,
) -> Option<(ast::LoadStmt, ast::LoadItem)> {
    let tok = root.token_at_offset(range.start()).right_biased()?;
    for ancestor in tok.parent_ancestors() {
        if let Some(item) = ast::LoadItem::cast(ancestor) {
            let load_stmt = ast::LoadStmt::cast(item.syntax().parent()?)?;
            return Some((load_stmt, item));
        }
    }
    None
}

fn find_call_expr_at_range(root: &SyntaxNode, range: TextRange) -> Option<ast::CallExpr> {
    let tok = root.token_at_offset(range.start()).right_biased()?;
    for ancestor in tok.parent_ancestors() {
        if let Some(call) = ast::CallExpr::cast(ancestor) {
            if call.syntax().text_range() == range
                || ranges_overlap(call.syntax().text_range(), range)
            {
                return Some(call);
            }
        }
    }
    None
}

pub(crate) fn code_actions(
    db: &Database,
    file_id: FileId,
    range: TextRange,
) -> Option<Vec<CodeAction>> {
    let file = db.get_file(file_id)?;
    let source = file.contents(db);
    let parse = parse(db, file);
    let root = parse.syntax(db);
    let sema = Semantics::new(db);
    let line_idx = line_index(db, file);
    let mut actions = Vec::new();

    // Diagnostic-driven quick fixes.
    for diag in diagnostics(db, file_id) {
        if diag.range.file_id != file_id || !ranges_overlap(diag.range.range, range) {
            continue;
        }

        if let Some(unused_name) = parse_unused_name(&diag.message) {
            if let Some((load_stmt, load_item)) = find_load_item_at_range(&root, diag.range.range) {
                if let Some(edit) = remove_load_item_edit(source, &load_stmt, &load_item) {
                    actions.push(CodeAction {
                        title: format!("Remove unused load item \"{}\"", unused_name),
                        kind: CodeActionKind::QuickFix,
                        edits: vec![(file_id, vec![edit])],
                    });
                }
            } else if !unused_name.starts_with('_') {
                actions.push(CodeAction {
                    title: format!("Prefix \"{}\" with \"_\"", unused_name),
                    kind: CodeActionKind::QuickFix,
                    edits: vec![(
                        file_id,
                        vec![TextEdit {
                            range: TextRange::new(
                                diag.range.range.start(),
                                diag.range.range.start(),
                            ),
                            new_text: "_".to_string(),
                        }],
                    )],
                });
            }
        } else if let Some(missing_attrs) = parse_missing_attrs(&diag.message) {
            if let Some(call) = find_call_expr_at_range(&root, diag.range.range) {
                if let Some(args) = call.arguments() {
                    let close_paren = args
                        .syntax()
                        .children_with_tokens()
                        .filter_map(|el| el.into_token())
                        .find(|t| t.kind() == T![')']);
                    if let Some(close_paren) = close_paren {
                        let callable = sema.resolve_call_expr(file, &call);
                        let params = callable.map(|c| c.params(db)).unwrap_or_default();
                        let call_line = line_idx.line_col(call.syntax().text_range().start()).line;
                        let close_line = line_idx.line_col(close_paren.text_range().start()).line;
                        let is_multiline = close_line > call_line;

                        let call_line_start: usize = source
                            [..call.syntax().text_range().start().into()]
                            .rfind('\n')
                            .map(|i| i + 1)
                            .unwrap_or(0);
                        let base_indent: String = source[call_line_start..]
                            .chars()
                            .take_while(|c| *c == ' ' || *c == '\t')
                            .collect();
                        let arg_indent = format!("{}    ", base_indent);

                        let entries: Vec<String> = missing_attrs
                            .iter()
                            .map(|attr| {
                                let stub = params
                                    .iter()
                                    .find(|(p, _)| {
                                        p.name(db).as_ref().is_some_and(|n| n.as_str() == *attr)
                                    })
                                    .map(|(_, ty)| stub_value_for_type(&ty.display(db).to_string()))
                                    .unwrap_or("\"\"");
                                format!("{} = {}", attr, stub)
                            })
                            .collect();

                        let has_existing_args = args.arguments().next().is_some();
                        let before_close = &source[..close_paren.text_range().start().into()];
                        let trimmed_before = before_close.trim_end();
                        let has_trailing_comma = trimmed_before.ends_with(',');

                        let insert_pos = close_paren.text_range().start();
                        let new_text = if is_multiline {
                            let mut buf = String::new();
                            if has_existing_args && !has_trailing_comma {
                                // Insert comma right after the last non-whitespace char.
                                buf.push(',');
                            }
                            if !before_close.ends_with('\n') {
                                buf.push('\n');
                            }
                            for entry in &entries {
                                buf.push_str(&arg_indent);
                                buf.push_str(entry);
                                buf.push_str(",\n");
                            }
                            buf.push_str(&base_indent);
                            let insert_start = if has_existing_args && !has_trailing_comma {
                                TextSize::from(trimmed_before.len() as u32)
                            } else {
                                insert_pos
                            };
                            let edit = TextEdit {
                                range: TextRange::new(insert_start, insert_pos),
                                new_text: buf,
                            };
                            actions.push(CodeAction {
                                title: "Add missing mandatory attributes".to_string(),
                                kind: CodeActionKind::QuickFix,
                                edits: vec![(file_id, vec![edit])],
                            });
                            continue;
                        } else if has_existing_args {
                            format!(", {}", entries.join(", "))
                        } else {
                            entries.join(", ")
                        };

                        actions.push(CodeAction {
                            title: "Add missing mandatory attributes".to_string(),
                            kind: CodeActionKind::QuickFix,
                            edits: vec![(
                                file_id,
                                vec![TextEdit {
                                    range: TextRange::new(insert_pos, insert_pos),
                                    new_text,
                                }],
                            )],
                        });
                    }
                }
            }
        } else if let Some(dup_val) = parse_duplicate_entry(&diag.message) {
            if let Some(tok) = root
                .token_at_offset(diag.range.range.start())
                .right_biased()
            {
                if let Some(list) = tok.parent_ancestors().find_map(ast::ListExpr::cast) {
                    if let Some(edit) = remove_list_elem_edit(&list, diag.range.range) {
                        actions.push(CodeAction {
                            title: format!("Remove duplicate entry \"{}\"", dup_val),
                            kind: CodeActionKind::QuickFix,
                            edits: vec![(file_id, vec![edit])],
                        });
                    }
                }
            }
        } else if let Some(undef_name) = parse_undefined_name(&diag.message) {
            let mut candidates: Vec<(String, FileId)> = Vec::new();
            let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
            for other_id in file_ids {
                if other_id == file_id {
                    continue;
                }
                let Some(other_file) = db.get_file(other_id) else {
                    continue;
                };
                if !matches!(
                    other_file.info(db),
                    Some(starpls_common::FileInfo::Bazel {
                        api_context: starpls_bazel::APIContext::Bzl
                            | starpls_bazel::APIContext::Scl,
                        is_external: false,
                    })
                ) {
                    continue;
                }
                let exports_sym = sema
                    .scope_for_module(other_file)
                    .exports()
                    .any(|(n, _)| n.as_str() == undef_name);
                if !exports_sym {
                    continue;
                }
                if let Some(label) = db.resolve_file_label(other_id) {
                    candidates.push((label, other_id));
                }
            }
            candidates.sort_by(|a, b| a.0.cmp(&b.0));
            candidates.truncate(8);

            for (label, _) in candidates {
                if let Some((title, edit)) =
                    make_load_import_action_edit(&root, source, &label, undef_name)
                {
                    actions.push(CodeAction {
                        title,
                        kind: CodeActionKind::QuickFix,
                        edits: vec![(file_id, vec![edit])],
                    });
                }
            }
        }
    }

    // Quick fix: remove unused load items overlapping `range` (for cases where no
    // HIR unused diagnostic is emitted for load items).
    let mut used_names = std::collections::HashSet::new();
    for node in root.descendants() {
        if let Some(name_ref) = ast::NameRef::cast(node) {
            if let Some(tok) = name_ref.name() {
                used_names.insert(tok.text().to_string());
            }
        }
    }
    for node in root.descendants() {
        let Some(load_stmt) = ast::LoadStmt::cast(node) else {
            continue;
        };
        if !ranges_overlap(load_stmt.syntax().text_range(), range) {
            continue;
        }
        for item in load_stmt.items() {
            if !ranges_overlap(item.syntax().text_range(), range) {
                continue;
            }
            let local_name = load_item_sort_key(&item);
            if local_name.is_empty() || used_names.contains(&local_name) {
                continue;
            }
            let title = format!("Remove unused load item \"{}\"", local_name);
            if actions.iter().any(|a| a.title == title) {
                continue;
            }
            if let Some(edit) = remove_load_item_edit(source, &load_stmt, &item) {
                actions.push(CodeAction {
                    title,
                    kind: CodeActionKind::QuickFix,
                    edits: vec![(file_id, vec![edit])],
                });
            }
        }
    }

    // Source action: sort load(...) items alphabetically.
    for node in root.descendants() {
        let Some(load_stmt) = ast::LoadStmt::cast(node) else {
            continue;
        };
        if !ranges_overlap(load_stmt.syntax().text_range(), range) {
            continue;
        }
        let items: Vec<ast::LoadItem> = load_stmt.items().collect();
        if items.len() < 2 {
            continue;
        }
        let keys: Vec<String> = items.iter().map(load_item_sort_key).collect();
        let mut sorted_indices: Vec<usize> = (0..items.len()).collect();
        sorted_indices.sort_by(|&a, &b| keys[a].cmp(&keys[b]));
        if sorted_indices
            .iter()
            .enumerate()
            .all(|(pos, &idx)| pos == idx)
        {
            continue;
        }

        let first_start = items.first().unwrap().syntax().text_range().start();
        let last_end = items.last().unwrap().syntax().text_range().end();
        let stmt_start_line = line_idx
            .line_col(load_stmt.syntax().text_range().start())
            .line;
        let stmt_end_line = line_idx.line_col(last_end).line;
        let is_multiline = stmt_end_line > stmt_start_line;

        let sorted_texts: Vec<&str> = sorted_indices
            .iter()
            .map(|&idx| {
                let r = items[idx].syntax().text_range();
                let s: usize = r.start().into();
                let e: usize = r.end().into();
                &source[s..e]
            })
            .collect();

        let new_text = if is_multiline {
            let first_line_start: usize = source[..first_start.into()]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(0);
            let indent: String = source[first_line_start..]
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect();
            let sep = format!(",\n{}", indent);
            sorted_texts.join(&sep)
        } else {
            sorted_texts.join(", ")
        };

        actions.push(CodeAction {
            title: "Sort load items alphabetically".to_string(),
            kind: CodeActionKind::SourceOrganizeImports,
            edits: vec![(
                file_id,
                vec![TextEdit {
                    range: TextRange::new(first_start, last_end),
                    new_text,
                }],
            )],
        });
    }

    // Quick fix: sort BUILD attribute string lists (`deps`, `srcs`, etc.) alphabetically.
    for node in root.descendants() {
        let Some(kw) = ast::KeywordArgument::cast(node) else {
            continue;
        };
        if !ranges_overlap(kw.syntax().text_range(), range) {
            continue;
        }
        let Some(attr_name_tok) = kw.name().and_then(|n| n.name()) else {
            continue;
        };
        let attr_name = attr_name_tok.text();
        if !SORTABLE_LIST_ATTRS.contains(&attr_name) {
            continue;
        }
        let Some(ast::Expression::List(list)) = kw.expr() else {
            continue;
        };
        let elems: Vec<ast::Expression> = list.elements().collect();
        if elems.len() < 2 {
            continue;
        }
        let mut vals = Vec::with_capacity(elems.len());
        let mut all_strings = true;
        for elem in &elems {
            if let ast::Expression::Literal(lit) = elem {
                if let ast::LiteralKind::String(s) = lit.kind() {
                    if let Some(v) = s.value() {
                        vals.push(v.to_string());
                        continue;
                    }
                }
            }
            all_strings = false;
            break;
        }
        if !all_strings {
            continue;
        }
        let mut sorted_indices: Vec<usize> = (0..vals.len()).collect();
        sorted_indices.sort_by(|&a, &b| vals[a].cmp(&vals[b]));
        if sorted_indices
            .iter()
            .enumerate()
            .all(|(pos, &idx)| pos == idx)
        {
            continue;
        }
        let first_start = elems.first().unwrap().syntax().text_range().start();
        let last_end = elems.last().unwrap().syntax().text_range().end();
        let is_multiline = line_idx.line_col(last_end).line > line_idx.line_col(first_start).line;
        let sorted_texts: Vec<&str> = sorted_indices
            .iter()
            .map(|&idx| {
                let r = elems[idx].syntax().text_range();
                let s: usize = r.start().into();
                let e: usize = r.end().into();
                &source[s..e]
            })
            .collect();
        let new_text = if is_multiline {
            let line_start: usize = source[..first_start.into()]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(0);
            let indent: String = source[line_start..]
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect();
            sorted_texts.join(&format!(",\n{}", indent))
        } else {
            sorted_texts.join(", ")
        };
        actions.push(CodeAction {
            title: format!("Sort \"{}\" alphabetically", attr_name),
            kind: CodeActionKind::QuickFix,
            edits: vec![(
                file_id,
                vec![TextEdit {
                    range: TextRange::new(first_start, last_end),
                    new_text,
                }],
            )],
        });
    }

    // Source action: file-wide organize load statements (merge duplicate modules, sort modules & items).
    if let Some(module) = ast::Module::cast(root.clone()) {
        let mut top_loads: Vec<ast::LoadStmt> = Vec::new();
        for stmt in module.statements() {
            if let ast::Statement::Load(load_stmt) = stmt {
                top_loads.push(load_stmt);
            } else if !top_loads.is_empty() {
                break;
            }
        }
        if !top_loads.is_empty() {
            let mut merged: std::collections::BTreeMap<String, Vec<(String, String)>> =
                std::collections::BTreeMap::new();
            let mut original_lines = Vec::new();
            for load_stmt in &top_loads {
                let r = load_stmt.syntax().text_range();
                let s: usize = r.start().into();
                let e: usize = r.end().into();
                original_lines.push(&source[s..e]);
                let Some(label) = load_stmt
                    .module()
                    .and_then(|m| m.name())
                    .and_then(ast::String::cast)
                    .and_then(|st| st.value())
                else {
                    continue;
                };
                let entry = merged.entry(label.to_string()).or_default();
                for item in load_stmt.items() {
                    let key = load_item_sort_key(&item);
                    let ir = item.syntax().text_range();
                    let is: usize = ir.start().into();
                    let ie: usize = ir.end().into();
                    let text = source[is..ie].to_string();
                    if !entry.iter().any(|(k, t)| k == &key && t == &text) {
                        entry.push((key, text));
                    }
                }
            }
            let mut organized_lines = Vec::new();
            for (label, mut items) in merged {
                items.sort_by(|a, b| a.0.cmp(&b.0));
                let item_texts: Vec<String> = items.into_iter().map(|(_, t)| t).collect();
                organized_lines.push(format!("load(\"{}\", {})", label, item_texts.join(", ")));
            }
            let organized = organized_lines.join("\n");
            let first_start = top_loads.first().unwrap().syntax().text_range().start();
            let last_end = top_loads.last().unwrap().syntax().text_range().end();
            let current_text = &source[first_start.into()..last_end.into()];
            if organized != current_text && !organized_lines.is_empty() {
                actions.push(CodeAction {
                    title: "Organize load statements".to_string(),
                    kind: CodeActionKind::SourceOrganizeImports,
                    edits: vec![(
                        file_id,
                        vec![TextEdit {
                            range: TextRange::new(first_start, last_end),
                            new_text: organized,
                        }],
                    )],
                });
            }
        }
    }

    if bzlmod::is_module_file(db, file_id) {
        let mut bulk_updates: Vec<TextEdit> = Vec::new();
        for dep in bzlmod::extract_bazel_deps(&root) {
            let meta = db.module_registry.module_metadata(&dep.name, false);
            let latest = meta
                .as_ref()
                .and_then(|m| m.latest_non_yanked_version())
                .map(|s| s.to_string());
            let resolved = db.module_registry.resolved_version(&dep.name);

            if let (Some(ver), Some(ver_inner)) = (dep.version.as_deref(), dep.version_inner_range)
            {
                if let Some(latest_ver) = latest.as_deref() {
                    if ver != latest_ver {
                        let edit = TextEdit {
                            range: ver_inner,
                            new_text: latest_ver.to_string(),
                        };
                        if compare_bzlmod_versions(latest_ver, ver) == std::cmp::Ordering::Greater {
                            bulk_updates.push(edit.clone());
                        }
                        if ranges_overlap(dep.call_range, range) {
                            actions.push(CodeAction {
                                title: format!("Update \"{}\" to \"{}\"", dep.name, latest_ver),
                                kind: CodeActionKind::QuickFix,
                                edits: vec![(file_id, vec![edit])],
                            });
                        }
                    }
                }
                if ranges_overlap(dep.call_range, range) {
                    if let Some(res) = resolved.as_ref() {
                        if res.version != ver && latest.as_deref() != Some(res.version.as_str()) {
                            actions.push(CodeAction {
                                title: format!(
                                    "Sync \"{}\" to resolved version \"{}\"",
                                    dep.name, res.version
                                ),
                                kind: CodeActionKind::QuickFix,
                                edits: vec![(
                                    file_id,
                                    vec![TextEdit {
                                        range: ver_inner,
                                        new_text: res.version.clone(),
                                    }],
                                )],
                            });
                        }
                    }
                }
            }
        }
        for ov in bzlmod::extract_overrides(&root) {
            if ov.directive != "single_version_override" || !ranges_overlap(ov.call_range, range) {
                continue;
            }
            if let (Some(ver), Some(ver_inner)) = (ov.version.as_deref(), ov.version_inner_range) {
                if let Some(latest_ver) = db
                    .module_registry
                    .module_metadata(&ov.module_name, false)
                    .and_then(|m| m.latest_non_yanked_version().map(|s| s.to_string()))
                {
                    if ver != latest_ver {
                        actions.push(CodeAction {
                            title: format!("Update \"{}\" to \"{}\"", ov.module_name, latest_ver),
                            kind: CodeActionKind::QuickFix,
                            edits: vec![(
                                file_id,
                                vec![TextEdit {
                                    range: ver_inner,
                                    new_text: latest_ver,
                                }],
                            )],
                        });
                    }
                }
            }
        }
        if bulk_updates.len() >= 2 {
            actions.push(CodeAction {
                title: "Update all outdated bazel_dep versions to latest".to_string(),
                kind: CodeActionKind::QuickFix,
                edits: vec![(file_id, bulk_updates)],
            });
        }
    }

    Some(actions)
}

#[cfg(test)]
mod tests {
    use starpls_syntax::TextRange;
    use starpls_syntax::TextSize;

    use crate::Analysis;
    use crate::InferenceOptions;

    fn apply_edits(source: &str, edits: &[crate::TextEdit]) -> String {
        let mut out = source.to_string();
        let mut sorted = edits.to_vec();
        sorted.sort_by_key(|a| std::cmp::Reverse(a.range.start()));
        for edit in sorted {
            let s: usize = edit.range.start().into();
            let e: usize = edit.range.end().into();
            out.replace_range(s..e, &edit.new_text);
        }
        out
    }

    #[test]
    fn test_code_action_prefix_unused_variable() {
        let code = "def f():\n    x$0 = 1\n";
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let actions = analysis
            .snapshot()
            .code_actions(file_id, TextRange::new(pos, pos))
            .unwrap()
            .unwrap();
        let action = actions
            .iter()
            .find(|a| a.title.contains("Prefix \"x\""))
            .expect("expected prefix action");
        assert_eq!(
            apply_edits("def f():\n    x = 1\n", &action.edits[0].1),
            "def f():\n    _x = 1\n"
        );
    }

    #[test]
    fn test_code_action_remove_unused_load_item() {
        let code = "load(\"//:defs.bzl\", \"a$0\", \"b\")\nb()\n";
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let actions = analysis
            .snapshot()
            .code_actions(file_id, TextRange::new(pos, pos))
            .unwrap()
            .unwrap();
        let action = actions
            .iter()
            .find(|a| a.title.contains("Remove unused load item \"a\""))
            .expect("expected remove load item action");
        assert_eq!(
            apply_edits(
                "load(\"//:defs.bzl\", \"a\", \"b\")\nb()\n",
                &action.edits[0].1
            ),
            "load(\"//:defs.bzl\", \"b\")\nb()\n"
        );
    }

    #[test]
    fn test_code_action_sort_load_items() {
        let code = "load(\"//:defs.bzl\", \"c$0\", \"a\", \"b\")\n";
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let actions = analysis
            .snapshot()
            .code_actions(file_id, TextRange::new(pos, pos))
            .unwrap()
            .unwrap();
        let action = actions
            .iter()
            .find(|a| a.title == "Sort load items alphabetically")
            .expect("expected sort load items action");
        assert_eq!(
            apply_edits(
                "load(\"//:defs.bzl\", \"c\", \"a\", \"b\")\n",
                &action.edits[0].1
            ),
            "load(\"//:defs.bzl\", \"a\", \"b\", \"c\")\n"
        );
    }

    #[test]
    fn test_code_action_add_missing_mandatory_attributes() {
        let code = r#"
def _impl(ctx):
    pass

my_rule = rule(
    implementation = _impl,
    attrs = {
        "src": attr.string(mandatory = True),
    },
)

my_r$0ule()
"#;
        let (mut analysis, loader) = Analysis::new_for_test_with_options(InferenceOptions {
            allow_unused_definitions: true,
            ..Default::default()
        });
        let mut fixture = starpls_hir::Fixture::new(&mut analysis.db);
        let file_id = fixture.add_file(&mut analysis.db, "//:defs.bzl", code);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture.cursor_pos.unwrap().1;
        let raw_code = code.replace("$0", "");
        let actions = analysis
            .snapshot()
            .code_actions(
                file_id,
                TextRange::new(pos, TextSize::from(raw_code.len() as u32)),
            )
            .unwrap()
            .unwrap();
        let action = actions
            .iter()
            .find(|a| a.title == "Add missing mandatory attributes")
            .expect("expected add missing mandatory attributes action");
        let updated = apply_edits(&raw_code, &action.edits[0].1);
        assert!(updated.contains("src = \"\""), "got:\n{}", updated);
    }

    #[test]
    fn test_code_action_auto_import_new_load() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = starpls_hir::Fixture::new(&mut analysis.db);
        fixture.add_file(&mut analysis.db, "//:defs.bzl", "def helper():\n    pass\n");
        let src = "hel$0per()\n";
        let main_id = fixture.add_file(&mut analysis.db, "//:main.bzl", src);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture.cursor_pos.unwrap().1;
        let actions = analysis
            .snapshot()
            .code_actions(main_id, TextRange::new(pos, pos))
            .unwrap()
            .unwrap();
        let action = actions
            .iter()
            .find(|a| a.title == "Import \"helper\" from \"//:defs.bzl\"")
            .expect("expected auto-import action");
        assert_eq!(
            apply_edits("helper()\n", &action.edits[0].1),
            "load(\"//:defs.bzl\", \"helper\")\nhelper()\n"
        );
    }

    #[test]
    fn test_code_action_auto_import_append_existing_load() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = starpls_hir::Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            "def alpha():\n    pass\ndef helper():\n    pass\n",
        );
        let src = "load(\"//:defs.bzl\", \"alpha\")\nalpha()\nhel$0per()\n";
        let main_id = fixture.add_file(&mut analysis.db, "//:main.bzl", src);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture.cursor_pos.unwrap().1;
        let actions = analysis
            .snapshot()
            .code_actions(main_id, TextRange::new(pos, pos))
            .unwrap()
            .unwrap();
        let action = actions
            .iter()
            .find(|a| a.title == "Add \"helper\" to load(\"//:defs.bzl\")")
            .expect("expected append-to-load action");
        assert_eq!(
            apply_edits(
                "load(\"//:defs.bzl\", \"alpha\")\nalpha()\nhelper()\n",
                &action.edits[0].1
            ),
            "load(\"//:defs.bzl\", \"alpha\", \"helper\")\nalpha()\nhelper()\n"
        );
    }

    #[test]
    fn test_code_action_remove_duplicate_and_sort_deps() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = starpls_hir::Fixture::new(&mut analysis.db);
        let src = "rust_library(name = \"a\", deps = [\":z\", \":a\", \":z\"])\n";
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            "rust_library(name = \"a\", deps = [\":z\", \":a\", \":$0z\"])\n",
            starpls_common::Dialect::Bazel,
            Some(starpls_common::FileInfo::Bazel {
                api_context: starpls_bazel::APIContext::Build,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture.cursor_pos.unwrap().1;
        let actions = analysis
            .snapshot()
            .code_actions(file_id, TextRange::new(pos, pos))
            .unwrap()
            .unwrap();
        let dedup = actions
            .iter()
            .find(|a| a.title == "Remove duplicate entry \":z\"")
            .expect("expected dedup action");
        assert_eq!(
            apply_edits(src, &dedup.edits[0].1),
            "rust_library(name = \"a\", deps = [\":z\", \":a\"])\n"
        );
        let sort = actions
            .iter()
            .find(|a| a.title == "Sort \"deps\" alphabetically")
            .expect("expected sort deps action");
        assert_eq!(
            apply_edits(src, &sort.edits[0].1),
            "rust_library(name = \"a\", deps = [\":a\", \":z\", \":z\"])\n"
        );
    }

    #[test]
    fn test_code_action_organize_loads() {
        let code = r#"load("//:b.bzl", "z", "a")
load("//:a.bzl", "m")
load("//:b.bzl", "k")
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let file_id = *fixture.path_to_file_id.values().next().unwrap();
        let actions = analysis
            .snapshot()
            .code_actions(file_id, TextRange::new(0.into(), 0.into()))
            .unwrap()
            .unwrap();
        let org = actions
            .iter()
            .find(|a| a.title == "Organize load statements")
            .expect("expected organize loads action");
        assert_eq!(
            apply_edits(code, &org.edits[0].1),
            "load(\"//:a.bzl\", \"m\")\nload(\"//:b.bzl\", \"a\", \"k\", \"z\")\n"
        );
    }

    #[test]
    fn test_code_action_update_module_versions() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use starpls_bazel::bzlmod::ModuleMetadata;
        use starpls_bazel::bzlmod::ResolvedModuleVersion;
        use starpls_bazel::APIContext;
        use starpls_common::Dialect;
        use starpls_common::FileInfo;
        use starpls_hir::Fixture;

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
                        versions: vec!["3.0.0".to_string(), "1.0.0".to_string()],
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

        let code = "bazel_dep(name = \"a\", version = \"1.0.0\")\nbazel_dep(name = \"b\", version = \"1.0.0\")\n";
        let mut fixture = Fixture::new(&mut analysis.db);
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            code,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Module,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let actions = analysis
            .snapshot()
            .code_actions(file_id, TextRange::new(0.into(), 10.into()))
            .unwrap()
            .unwrap();
        let update_a = actions
            .iter()
            .find(|a| a.title == "Update \"a\" to \"2.0.0\"")
            .expect("expected update a action");
        assert_eq!(
            apply_edits(code, &update_a.edits[0].1),
            "bazel_dep(name = \"a\", version = \"2.0.0\")\nbazel_dep(name = \"b\", version = \"1.0.0\")\n"
        );
        assert!(actions
            .iter()
            .any(|a| a.title == "Sync \"a\" to resolved version \"1.5.0\""));
        let update_all = actions
            .iter()
            .find(|a| a.title == "Update all outdated bazel_dep versions to latest")
            .expect("expected bulk update action");
        assert_eq!(
            apply_edits(code, &update_all.edits[0].1),
            "bazel_dep(name = \"a\", version = \"2.0.0\")\nbazel_dep(name = \"b\", version = \"3.0.0\")\n"
        );
    }
}
