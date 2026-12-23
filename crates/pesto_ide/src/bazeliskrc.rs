use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use pesto_bazel::bazeliskrc::BazeliskValueKind;
use pesto_bazel::bazeliskrc::BazeliskrcItem;
use pesto_bazel::bazeliskrc::FORMAT_URL_PLACEHOLDERS;
use pesto_bazel::bazeliskrc::all_options;
use pesto_bazel::bazeliskrc::lookup_option;
use pesto_bazel::bazeliskrc::parse;
use pesto_bazel::bazeliskrc::suggest_similar_option;
use pesto_bazel::bazeliskrc::validate_fallback_version;
use pesto_bazel::bazeliskrc::validate_format_url;
use pesto_bazel::bazeliskrc::validate_incompatible_flags;
use pesto_bazel::bazeliskrc::validate_sha256;
use pesto_bazel::bazeliskrc::validate_truthy_bool;
use pesto_bazel::bazeliskrc::validate_url;
use pesto_bazel::bazeliskrc::validate_version_spec;
use pesto_bazel::bazelrc::Span;
use pesto_common::Db as _;
use pesto_common::Diagnostic;
use pesto_common::FileId;
use pesto_common::FileRange;
use pesto_common::Severity;
use pesto_common::line_index;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;

use crate::CodeAction;
use crate::CodeActionKind;
use crate::CompletionItem;
use crate::CompletionItemKind;
use crate::CompletionMode;
use crate::Database;
use crate::DocumentHighlight;
use crate::DocumentHighlightKind;
use crate::DocumentLink;
use crate::DocumentLinkTarget;
use crate::DocumentSymbol;
use crate::Edit;
use crate::FilePosition;
use crate::FoldingRange;
use crate::FoldingRangeKind;
use crate::Hover;
use crate::LocationLink;
use crate::Markup;
use crate::SelectionRange;
use crate::SemanticToken;
use crate::SemanticTokenType;
use crate::SymbolKind;
use crate::TextEdit;
use crate::completions::CompletionRelevance;
use crate::semantic_token_modifier;

fn to_text_range(span: Span) -> TextRange {
    TextRange::new(
        TextSize::from(span.start as u32),
        TextSize::from(span.end as u32),
    )
}

fn has_surrounding_quotes(value: &str) -> bool {
    value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
}

fn is_local_path_value(value: &str) -> bool {
    value.starts_with('/') || value.starts_with("~/") || value.starts_with("./")
}

fn expand_tilde(value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return Path::new(&home).join(rest);
    }
    PathBuf::from(value)
}

pub(crate) fn diagnostics(db: &Database, file_id: FileId) -> Vec<Diagnostic> {
    let Some(file) = db.get_file(file_id) else {
        return Vec::new();
    };
    let parsed = parse(file.contents(db));
    let mut diags = Vec::new();

    for err in &parsed.errors {
        diags.push(Diagnostic {
            message: err.message.clone(),
            range: FileRange {
                file_id,
                range: to_text_range(err.span),
            },
            severity: Severity::Error,
            tags: None,
        });
    }

    let mut seen_keys: HashMap<String, Span> = HashMap::new();
    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };

        if let Some(prev_span) = seen_keys.insert(entry.key.clone(), entry.key_span) {
            diags.push(Diagnostic {
                message: format!("Duplicate key `{}` (shadowed by a later line)", entry.key),
                range: FileRange {
                    file_id,
                    range: to_text_range(prev_span),
                },
                severity: Severity::Warning,
                tags: None,
            });
        }

        if has_surrounding_quotes(&entry.value) {
            diags.push(Diagnostic {
                message:
                    "Bazelisk does not strip quotes in `.bazeliskrc`; remove surrounding quotes"
                        .to_string(),
                range: FileRange {
                    file_id,
                    range: to_text_range(entry.value_span),
                },
                severity: Severity::Warning,
                tags: None,
            });
        }

        if let Some(hash_idx) = entry.value.find(" #") {
            let start = entry.value_span.start + hash_idx;
            diags.push(Diagnostic {
                message: "Bazelisk does not strip inline `#` comments from values in `.bazeliskrc`"
                    .to_string(),
                range: FileRange {
                    file_id,
                    range: to_text_range(Span::new(start, entry.value_span.end)),
                },
                severity: Severity::Warning,
                tags: None,
            });
        }

        let Some(spec) = lookup_option(&entry.key) else {
            let hint = suggest_similar_option(&entry.key)
                .map_or_default(|s| format!("; did you mean `{}`?", s.key));
            diags.push(Diagnostic {
                message: format!("Unknown `.bazeliskrc` option `{}`{hint}", entry.key),
                range: FileRange {
                    file_id,
                    range: to_text_range(entry.key_span),
                },
                severity: Severity::Warning,
                tags: None,
            });
            continue;
        };

        if spec.value_kind == BazeliskValueKind::Token && !entry.value.is_empty() {
            diags.push(Diagnostic {
                message: "Avoid committing `BAZELISK_GITHUB_TOKEN` in a shared `.bazeliskrc`; prefer `~/.bazeliskrc` or an environment variable".to_string(),
                range: FileRange {
                    file_id,
                    range: to_text_range(entry.key_span),
                },
                severity: Severity::Warning,
                tags: None,
            });
        }

        let unquoted = if has_surrounding_quotes(&entry.value) {
            &entry.value[1..entry.value.len() - 1]
        } else {
            entry.value.as_str()
        };

        let (msg, severity) = match spec.value_kind {
            BazeliskValueKind::Version => (validate_version_spec(unquoted), Severity::Warning),
            BazeliskValueKind::FallbackVersion => {
                (validate_fallback_version(unquoted), Severity::Warning)
            }
            BazeliskValueKind::Sha256 => (validate_sha256(unquoted), Severity::Error),
            BazeliskValueKind::Url => (validate_url(unquoted), Severity::Error),
            BazeliskValueKind::FormatUrl => (validate_format_url(unquoted), Severity::Error),
            BazeliskValueKind::Bool => (validate_truthy_bool(unquoted), Severity::Warning),
            BazeliskValueKind::FlagList => {
                (validate_incompatible_flags(unquoted), Severity::Warning)
            }
            BazeliskValueKind::Path | BazeliskValueKind::Token | BazeliskValueKind::String => {
                (None, Severity::Warning)
            }
        };

        if let Some(message) = msg {
            diags.push(Diagnostic {
                message,
                range: FileRange {
                    file_id,
                    range: to_text_range(entry.value_span),
                },
                severity,
                tags: None,
            });
        }
    }

    diags
}

pub(crate) fn completions(
    db: &Database,
    pos: FilePosition,
    _trigger_character: Option<String>,
    allow_snippets: bool,
) -> Option<Vec<CompletionItem>> {
    let file = db.get_file(pos.file_id)?;
    let contents = file.contents(db);
    let offset: usize = pos.pos.into();
    let offset = offset.min(contents.len());

    let line_start = contents[..offset].rfind('\n').map_or(0, |i| i + 1);
    let before = &contents[line_start..offset];
    let trimmed = before.trim_start_matches([' ', '\t']);
    if trimmed.starts_with('#') {
        return None;
    }

    let leading_ws = before.len() - trimmed.len();
    let mut items = Vec::new();

    if let Some(eq_rel) = trimmed.find('=') {
        let key = trimmed[..eq_rel].trim();
        let val_prefix_start = line_start + leading_ws + eq_rel + 1;
        let val_range = TextRange::new(
            TextSize::from(val_prefix_start as u32),
            TextSize::from(offset as u32),
        );
        let Some(spec) = lookup_option(key) else {
            return Some(items);
        };

        match spec.value_kind {
            BazeliskValueKind::Version => {
                if let Some(ws_root) = db.loader.workspace_root()
                    && let Ok(bv) = fs::read_to_string(ws_root.join(".bazelversion"))
                {
                    let bv_trimmed = bv.trim();
                    if !bv_trimmed.is_empty() {
                        items.push(CompletionItem {
                            label: bv_trimmed.to_string(),
                            kind: CompletionItemKind::Constant,
                            mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range: val_range,
                                new_text: bv_trimmed.to_string(),
                            }))),
                            filter_text: None,
                            detail: Some("from .bazelversion".to_string()),
                            documentation: None,
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                            relevance: CompletionRelevance::Ranked(0),
                        });
                    }
                }
                for &val in spec.suggested_values {
                    items.push(CompletionItem {
                        label: val.to_string(),
                        kind: CompletionItemKind::Constant,
                        mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range: val_range,
                            new_text: val.to_string(),
                        }))),
                        filter_text: None,
                        detail: Some("Bazel version alias".to_string()),
                        documentation: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(1),
                    });
                }
            }
            BazeliskValueKind::FormatUrl => {
                let typed = &contents[val_prefix_start..offset];
                if typed.ends_with('%') {
                    let pct_range = TextRange::new(
                        TextSize::from(offset.saturating_sub(1) as u32),
                        TextSize::from(offset as u32),
                    );
                    for &(ph, doc) in FORMAT_URL_PLACEHOLDERS {
                        items.push(CompletionItem {
                            label: ph.to_string(),
                            kind: CompletionItemKind::Constant,
                            mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range: pct_range,
                                new_text: ph.to_string(),
                            }))),
                            filter_text: None,
                            detail: Some("placeholder".to_string()),
                            documentation: Some(doc.to_string()),
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                            relevance: CompletionRelevance::Ranked(0),
                        });
                    }
                } else {
                    for &val in spec.suggested_values {
                        items.push(CompletionItem {
                            label: val.to_string(),
                            kind: CompletionItemKind::Constant,
                            mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range: val_range,
                                new_text: val.to_string(),
                            }))),
                            filter_text: None,
                            detail: Some("example template".to_string()),
                            documentation: None,
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                            relevance: CompletionRelevance::Ranked(0),
                        });
                    }
                    for &(ph, doc) in FORMAT_URL_PLACEHOLDERS {
                        items.push(CompletionItem {
                            label: ph.to_string(),
                            kind: CompletionItemKind::Constant,
                            mode: Some(CompletionMode::InsertText(ph.to_string())),
                            filter_text: None,
                            detail: Some("placeholder".to_string()),
                            documentation: Some(doc.to_string()),
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                            relevance: CompletionRelevance::VariableOrKeyword,
                        });
                    }
                }
            }
            BazeliskValueKind::FlagList => {
                let typed = &contents[val_prefix_start..offset];
                let seg_start = val_prefix_start + typed.rfind(',').map_or(0, |i| i + 1);
                let seg_range = TextRange::new(
                    TextSize::from(seg_start as u32),
                    TextSize::from(offset as u32),
                );
                for flag in db.flag_catalog.incompatible_flags() {
                    items.push(CompletionItem {
                        label: format!("--{}", flag.name),
                        kind: CompletionItemKind::Field,
                        mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range: seg_range,
                            new_text: format!("--{}", flag.name),
                        }))),
                        filter_text: None,
                        detail: Some("incompatible flag".to_string()),
                        documentation: (!flag.documentation.is_empty())
                            .then(|| flag.documentation.clone()),
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(0),
                    });
                }
            }
            _ => {
                for &val in spec.suggested_values {
                    items.push(CompletionItem {
                        label: val.to_string(),
                        kind: CompletionItemKind::Constant,
                        mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range: val_range,
                            new_text: val.to_string(),
                        }))),
                        filter_text: None,
                        detail: None,
                        documentation: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(0),
                    });
                }
            }
        }
        return Some(items);
    }

    // Key completion
    let key_range = TextRange::new(
        TextSize::from((line_start + leading_ws) as u32),
        TextSize::from(offset as u32),
    );
    for spec in all_options() {
        let (new_text, is_snippet) = if allow_snippets {
            (format!("{}=$0", spec.key), true)
        } else {
            (format!("{}=", spec.key), false)
        };
        items.push(CompletionItem {
            label: spec.key.to_string(),
            kind: CompletionItemKind::Variable,
            mode: Some(CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                range: key_range,
                new_text,
            }))),
            filter_text: None,
            detail: Some(spec.summary.to_string()),
            documentation: Some(format!(
                "{}\n\n```env\n{}\n```",
                spec.description, spec.example
            )),
            is_snippet,
            additional_text_edits: Vec::new(),
            relevance: CompletionRelevance::Ranked(0),
        });
    }

    Some(items)
}

pub(crate) fn hover(db: &Database, pos: FilePosition) -> Option<Hover> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse(file.contents(db));
    let offset: usize = pos.pos.into();

    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };
        let spec = lookup_option(&entry.key)?;
        if entry.key_span.contains_inclusive(offset) {
            let md = format!(
                "**`{}`**\n\n{}\n\n{}\n\n```env\n{}\n```",
                spec.key, spec.summary, spec.description, spec.example
            );
            return Some(Hover {
                contents: Markup { value: md },
                range: Some(to_text_range(entry.key_span)),
            });
        }
        if entry.value_span.contains_inclusive(offset) {
            match spec.value_kind {
                BazeliskValueKind::FormatUrl => {
                    let mut md = String::from("**Format URL placeholders**\n\n");
                    for &(ph, doc) in FORMAT_URL_PLACEHOLDERS {
                        let _ = writeln!(md, "- `{ph}` — {doc}");
                    }
                    return Some(Hover {
                        contents: Markup { value: md },
                        range: Some(to_text_range(entry.value_span)),
                    });
                }
                BazeliskValueKind::Version => {
                    let md = format!(
                        "**Bazel version specifier:** `{}`\n\nAccepts exact versions (`9.4.0`), major aliases (`9.x`), `latest`, `last_green`, `last_rc`, `rolling`, commit SHAs, forks (`fork/ver`), or local binary paths.",
                        entry.value
                    );
                    return Some(Hover {
                        contents: Markup { value: md },
                        range: Some(to_text_range(entry.value_span)),
                    });
                }
                BazeliskValueKind::FlagList => {
                    let rel = offset.saturating_sub(entry.value_span.start);
                    for part in entry.value.split(',') {
                        let part_start = part.as_ptr() as usize - entry.value.as_ptr() as usize;
                        let part_end = part_start + part.len();
                        if rel >= part_start && rel <= part_end {
                            let flag_name = part.trim().trim_start_matches("--");
                            if let Some(m) = db.flag_catalog.lookup_flag(flag_name) {
                                let md = if m.flag.documentation.is_empty() {
                                    format!("**`--{}`**", m.flag.name)
                                } else {
                                    format!("**`--{}`**\n\n{}", m.flag.name, m.flag.documentation)
                                };
                                return Some(Hover {
                                    contents: Markup { value: md },
                                    range: Some(to_text_range(Span::new(
                                        entry.value_span.start + part_start,
                                        entry.value_span.start + part_end,
                                    ))),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub(crate) fn document_symbols(db: &Database, file_id: FileId) -> Option<Vec<DocumentSymbol>> {
    let file = db.get_file(file_id)?;
    let parsed = parse(file.contents(db));
    let mut symbols = Vec::new();
    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };
        symbols.push(DocumentSymbol {
            name: entry.key.clone(),
            detail: (!entry.value.is_empty()).then(|| entry.value.clone()),
            kind: SymbolKind::Property,
            tags: None,
            range: to_text_range(entry.span),
            selection_range: to_text_range(entry.key_span),
            children: None,
        });
    }
    Some(symbols)
}

pub(crate) fn document_links(db: &Database, file_id: FileId) -> Option<Vec<DocumentLink>> {
    let file = db.get_file(file_id)?;
    let parsed = parse(file.contents(db));
    let mut links = Vec::new();
    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };
        let Some(spec) = lookup_option(&entry.key) else {
            continue;
        };
        if matches!(
            spec.value_kind,
            BazeliskValueKind::Path | BazeliskValueKind::Version
        ) && is_local_path_value(&entry.value)
        {
            let target = expand_tilde(&entry.value);
            if target.exists() {
                links.push(DocumentLink {
                    range: to_text_range(entry.value_span),
                    target: DocumentLinkTarget::Path(target),
                    tooltip: Some(entry.value.clone()),
                });
            }
        }
    }
    Some(links)
}

pub(crate) fn goto_definition(db: &Database, pos: FilePosition) -> Option<Vec<LocationLink>> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse(file.contents(db));
    let offset: usize = pos.pos.into();
    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };
        if entry.key_span.contains_inclusive(offset)
            && let Some(spec) = lookup_option(&entry.key)
        {
            return Some(crate::builtin_stubs::resolve_bazeliskrc_option(
                spec.key,
                to_text_range(entry.key_span),
            ));
        }
        if !entry.value_span.contains_inclusive(offset) {
            continue;
        }
        let spec = lookup_option(&entry.key)?;
        if matches!(
            spec.value_kind,
            BazeliskValueKind::Path | BazeliskValueKind::Version
        ) && is_local_path_value(&entry.value)
        {
            let target = expand_tilde(&entry.value);
            if target.exists() {
                return Some(vec![LocationLink::External {
                    origin_selection_range: Some(to_text_range(entry.value_span)),
                    target_path: target,
                }]);
            }
        }
    }
    None
}

pub(crate) fn document_highlight(
    db: &Database,
    pos: FilePosition,
) -> Option<Vec<DocumentHighlight>> {
    let file = db.get_file(pos.file_id)?;
    let parsed = parse(file.contents(db));
    let offset: usize = pos.pos.into();
    let target_key = parsed.items.iter().find_map(|item| {
        let BazeliskrcItem::Entry(entry) = item else {
            return None;
        };
        entry
            .key_span
            .contains_inclusive(offset)
            .then(|| entry.key.clone())
    })?;
    let highlights = parsed
        .items
        .iter()
        .filter_map(|item| {
            let BazeliskrcItem::Entry(entry) = item else {
                return None;
            };
            (entry.key == target_key).then(|| DocumentHighlight {
                range: to_text_range(entry.key_span),
                kind: DocumentHighlightKind::Write,
            })
        })
        .collect();
    Some(highlights)
}

pub(crate) fn semantic_tokens(
    db: &Database,
    file_id: FileId,
    range: Option<TextRange>,
) -> Option<Vec<SemanticToken>> {
    let file = db.get_file(file_id)?;
    let parsed = parse(file.contents(db));
    let mut tokens = Vec::new();
    let mut push = |span: Span, token_type: SemanticTokenType, modifiers: u32| {
        let r = to_text_range(span);
        if !crate::semantic_tokens::in_range(r, range) {
            return;
        }
        tokens.push(SemanticToken {
            range: r,
            token_type,
            modifiers,
        });
    };

    // Leave version numbers, booleans, URL placeholders and paths to the grammar.
    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };
        if lookup_option(&entry.key).is_some() {
            push(
                entry.key_span,
                SemanticTokenType::Property,
                semantic_token_modifier::DEFAULT_LIBRARY,
            );
        } else {
            push(entry.key_span, SemanticTokenType::Variable, 0);
        }
    }

    tokens.sort_by_key(|t| (t.range.start(), t.range.end()));
    Some(tokens)
}

pub(crate) fn folding_ranges(db: &Database, file_id: FileId) -> Option<Vec<FoldingRange>> {
    let file = db.get_file(file_id)?;
    let parsed = parse(file.contents(db));
    let li = line_index(db, file);
    let mut ranges = Vec::new();
    let mut comment_block: Option<(u32, u32)> = None;

    for item in &parsed.items {
        if let BazeliskrcItem::Comment { span, .. } = item {
            let s = li.line_col(TextSize::from(span.start as u32)).line;
            let e = li
                .line_col(TextSize::from(span.end.saturating_sub(1) as u32))
                .line;
            match &mut comment_block {
                Some((_, end)) if s <= *end + 1 => *end = e,
                _ => {
                    if let Some((bs, be)) = comment_block.take()
                        && be > bs
                    {
                        ranges.push(FoldingRange {
                            start_line: bs,
                            end_line: be,
                            kind: Some(FoldingRangeKind::Comment),
                        });
                    }
                    comment_block = Some((s, e));
                }
            }
        } else if let Some((bs, be)) = comment_block.take()
            && be > bs
        {
            ranges.push(FoldingRange {
                start_line: bs,
                end_line: be,
                kind: Some(FoldingRangeKind::Comment),
            });
        }
    }
    if let Some((bs, be)) = comment_block
        && be > bs
    {
        ranges.push(FoldingRange {
            start_line: bs,
            end_line: be,
            kind: Some(FoldingRangeKind::Comment),
        });
    }
    Some(ranges)
}

pub(crate) fn code_actions(
    db: &Database,
    file_id: FileId,
    range: TextRange,
) -> Option<Vec<CodeAction>> {
    let file = db.get_file(file_id)?;
    let parsed = parse(file.contents(db));
    let mut actions = Vec::new();

    let overlaps = |span: Span| {
        let r = to_text_range(span);
        r.start() <= range.end() && range.start() <= r.end()
    };

    for item in &parsed.items {
        let BazeliskrcItem::Entry(entry) = item else {
            continue;
        };
        if overlaps(entry.value_span) && has_surrounding_quotes(&entry.value) {
            let unquoted = &entry.value[1..entry.value.len() - 1];
            actions.push(CodeAction {
                title: "Remove surrounding quotes".to_string(),
                kind: CodeActionKind::QuickFix,
                edits: vec![(
                    file_id,
                    vec![TextEdit {
                        range: to_text_range(entry.value_span),
                        new_text: unquoted.to_string(),
                    }],
                )],
            });
        }
        if overlaps(entry.key_span)
            && lookup_option(&entry.key).is_none()
            && let Some(suggested) = suggest_similar_option(&entry.key)
        {
            actions.push(CodeAction {
                title: format!("Replace `{}` with `{}`", entry.key, suggested.key),
                kind: CodeActionKind::QuickFix,
                edits: vec![(
                    file_id,
                    vec![TextEdit {
                        range: to_text_range(entry.key_span),
                        new_text: suggested.key.to_string(),
                    }],
                )],
            });
        }
    }

    Some(actions)
}

pub(crate) fn selection_ranges(
    db: &Database,
    file_id: FileId,
    positions: Vec<TextSize>,
) -> Option<Vec<SelectionRange>> {
    let file = db.get_file(file_id)?;
    let contents = file.contents(db);
    let parsed = parse(contents);
    let full = TextRange::new(TextSize::from(0), TextSize::from(contents.len() as u32));

    let out = positions
        .into_iter()
        .map(|pos| {
            let off: usize = pos.into();
            let mut chain = vec![full];
            for item in &parsed.items {
                match item {
                    BazeliskrcItem::Entry(entry) if entry.span.contains_inclusive(off) => {
                        chain.push(to_text_range(entry.span));
                        if entry.key_span.contains_inclusive(off) {
                            chain.push(to_text_range(entry.key_span));
                        } else if entry.value_span.contains_inclusive(off) {
                            chain.push(to_text_range(entry.value_span));
                        }
                        break;
                    }
                    BazeliskrcItem::Comment { span, .. } if span.contains_inclusive(off) => {
                        chain.push(to_text_range(*span));
                        break;
                    }
                    _ => {}
                }
            }
            let mut node: Option<SelectionRange> = None;
            for r in chain {
                if node.as_ref().is_some_and(|n| n.range == r) {
                    continue;
                }
                node = Some(SelectionRange {
                    range: r,
                    parent: node.map(Box::new),
                });
            }
            node.unwrap_or(SelectionRange {
                range: full,
                parent: None,
            })
        })
        .collect();
    Some(out)
}

pub(crate) fn show_syntax_tree(db: &Database, file_id: FileId) -> Option<String> {
    let file = db.get_file(file_id)?;
    Some(parse(file.contents(db)).format_syntax_tree())
}

#[cfg(test)]
mod tests {
    use pesto_bazel::APIContext;
    use pesto_common::FileInfo;
    use pesto_common::Severity;
    use pesto_hir::Fixture;
    use pesto_syntax::TextRange;
    use pesto_syntax::TextSize;

    use crate::Analysis;
    use crate::FilePosition;
    use crate::LocationLink;

    fn make_file(contents: &str) -> (Analysis, pesto_common::FileId) {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let id = fixture.add_file_with_options(
            &mut analysis.db,
            ".bazeliskrc",
            contents,
            FileInfo {
                api_context: APIContext::Bazeliskrc,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        (analysis, id)
    }

    #[test]
    fn repo_bazeliskrc_has_zero_diagnostics() {
        let contents = include_str!("../../../.bazeliskrc");
        let (analysis, id) = make_file(contents);
        let diags = analysis.snapshot().diagnostics(id).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn diagnostics_completions_hover_and_code_actions() {
        let src = "\
USE_BAZEL_VERSIN=\"9.4.0\"
BAZELISK_VERIFY_SHA256=not_a_sha
USE_BAZEL_VERSION=
BAZELISK_FORMAT_URL=https://mirror.example.com/%
";
        let (analysis, id) = make_file(src);
        let snap = analysis.snapshot();

        let diags = snap.diagnostics(id).unwrap();
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("did you mean `USE_BAZEL_VERSION`"))
        );
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("remove surrounding quotes"))
        );
        assert!(
            diags
                .iter()
                .any(|d| d.severity == Severity::Error && d.message.contains("64-character"))
        );

        // Key quick fix + strip quotes quick fix
        let actions = snap
            .code_actions(id, TextRange::new(TextSize::from(0), TextSize::from(24)))
            .unwrap()
            .unwrap();
        assert!(
            actions
                .iter()
                .any(|a| a.title == "Replace `USE_BAZEL_VERSIN` with `USE_BAZEL_VERSION`")
        );
        assert!(
            actions
                .iter()
                .any(|a| a.title == "Remove surrounding quotes")
        );

        // Value completion for USE_BAZEL_VERSION
        let ver_off = src.find("USE_BAZEL_VERSION=").unwrap() + "USE_BAZEL_VERSION=".len();
        let ver_items = snap
            .completions(
                FilePosition {
                    file_id: id,
                    pos: (ver_off as u32).into(),
                },
                Some("=".to_string()),
                false,
            )
            .unwrap()
            .unwrap();
        assert!(ver_items.iter().any(|i| i.label == "last_green"));

        // Format URL placeholder completion
        let fmt_off = src.find("example.com/%").unwrap() + "example.com/%".len();
        let fmt_items = snap
            .completions(
                FilePosition {
                    file_id: id,
                    pos: (fmt_off as u32).into(),
                },
                Some("%".to_string()),
                false,
            )
            .unwrap()
            .unwrap();
        assert!(fmt_items.iter().any(|i| i.label == "%v"));
    }

    #[test]
    fn goto_definition_for_bazeliskrc_option_key() {
        let src = "USE_BAZEL_VERSION=9.4.0\n";
        let (analysis, id) = make_file(src);
        let snap = analysis.snapshot();
        let links = snap
            .goto_definition(
                FilePosition {
                    file_id: id,
                    pos: 4.into(),
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(links.len(), 1);
        let LocationLink::Virtual {
            virtual_path,
            target_selection_range,
            ..
        } = &links[0]
        else {
            panic!("expected Virtual link, got {:?}", links[0]);
        };
        assert_eq!(virtual_path, "bazeliskrc/options.bazeliskrc");
        let content = snap.virtual_document(virtual_path).unwrap().unwrap();
        let start: usize = target_selection_range.start().into();
        let end: usize = target_selection_range.end().into();
        assert_eq!(&content[start..end], "USE_BAZEL_VERSION");
    }

    #[test]
    fn semantic_tokens_leave_values_and_operators_to_the_grammar() {
        let src = "USE_BAZEL_VERSION=8.0.0\r\nBAZELISK_NOJDK=true\nCUSTOM=/a/path\n";
        let (analysis, id) = make_file(src);
        let snapshot = analysis.snapshot();
        let full = snapshot.semantic_tokens(id, None).unwrap().unwrap();
        let names: Vec<_> = full
            .iter()
            .map(|token| &src[std::ops::Range::<usize>::from(token.range)])
            .collect();
        assert_eq!(names, ["USE_BAZEL_VERSION", "BAZELISK_NOJDK", "CUSTOM"]);
        let operator = TextRange::new(full[0].range.end(), full[1].range.start());
        assert!(
            snapshot
                .semantic_tokens(id, Some(operator))
                .unwrap()
                .unwrap()
                .is_empty()
        );
    }
}
