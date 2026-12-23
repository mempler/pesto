use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::anyhow;
use line_index::LineIndex;
use line_index::WideEncoding;
use line_index::WideLineCol;
use pesto_common::Diagnostic;
use pesto_common::DiagnosticTag;
use pesto_common::FileId;
use pesto_common::Severity;
use pesto_ide::DocumentSymbol;
use pesto_ide::SemanticToken;
use pesto_ide::SymbolKind;
use pesto_ide::SymbolTag;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;

use crate::server::ServerSnapshot;

pub(crate) const VIRTUAL_BUILTIN_SCHEME: &str = "pesto-builtin";
pub(crate) const VIRTUAL_BUILTIN_AUTHORITY: &str = "bazel";

pub(crate) fn path_buf_from_url(uri: &lsp_types::Uri) -> anyhow::Result<PathBuf> {
    url::Url::parse(uri.as_str())
        .map_err(|err| anyhow!("invalid url {}: {err}", uri.as_str()))?
        .to_file_path()
        .map_err(|()| anyhow!("url is not a file: {}", uri.as_str()))
}

pub(crate) fn url_from_path_buf(path: impl AsRef<Path>) -> Option<lsp_types::Uri> {
    let url = url::Url::from_file_path(path).ok()?;
    // File URLs can contain literal brackets and pipes that LSP URIs reject.
    // Escape only the path, preserving the authority and existing escapes.
    if !url.path().contains(['[', ']', '|']) {
        return url.as_str().parse().ok();
    }
    let mut uri = url[..url::Position::BeforePath].to_owned();
    for ch in url.path().chars() {
        match ch {
            '[' => uri.push_str("%5B"),
            ']' => uri.push_str("%5D"),
            '|' => uri.push_str("%7C"),
            other => uri.push(other),
        }
    }
    uri.parse().ok()
}

pub(crate) fn virtual_url_from_path(virtual_path: &str) -> Option<lsp_types::Uri> {
    let trimmed = virtual_path.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains("..") {
        return None;
    }
    format!("{VIRTUAL_BUILTIN_SCHEME}://{VIRTUAL_BUILTIN_AUTHORITY}/{trimmed}")
        .parse()
        .ok()
}

pub(crate) fn virtual_path_from_url(uri: &lsp_types::Uri) -> Option<String> {
    let parsed = url::Url::parse(uri.as_str()).ok()?;
    if parsed.scheme() != VIRTUAL_BUILTIN_SCHEME {
        return None;
    }
    if parsed.host_str() != Some(VIRTUAL_BUILTIN_AUTHORITY) {
        return None;
    }
    let path = parsed.path().trim_start_matches('/');
    if path.is_empty() || path.contains("..") {
        return None;
    }
    Some(path.to_string())
}

pub(crate) fn lsp_diagnostic_from_native(
    diagnostic: Diagnostic,
    line_index: &LineIndex,
) -> Option<lsp_types::Diagnostic> {
    Some(lsp_types::Diagnostic {
        range: lsp_range_from_text_range(diagnostic.range.range, line_index)?,
        severity: Some(lsp_severity_from_native(diagnostic.severity)),
        code: None,
        code_description: None,
        source: Some("pesto".to_string()),
        message: diagnostic.message,
        related_information: None,
        tags: diagnostic.tags.map(|tags| {
            tags.into_iter()
                .map(|tag| match tag {
                    DiagnosticTag::Unnecessary => lsp_types::DiagnosticTag::UNNECESSARY,
                    DiagnosticTag::Deprecated => lsp_types::DiagnosticTag::DEPRECATED,
                })
                .collect()
        }),
        data: None,
    })
}

pub(crate) fn lsp_range_from_text_range(
    text_range: TextRange,
    line_index: &LineIndex,
) -> Option<lsp_types::Range> {
    let start = line_index.to_wide(WideEncoding::Utf16, line_index.line_col(text_range.start()))?;
    let end = line_index.to_wide(WideEncoding::Utf16, line_index.line_col(text_range.end()))?;
    Some(lsp_types::Range {
        start: lsp_types::Position {
            line: start.line,
            character: start.col,
        },
        end: lsp_types::Position {
            line: end.line,
            character: end.col,
        },
    })
}

fn wide_line_col_from_lsp_position(pos: lsp_types::Position) -> WideLineCol {
    WideLineCol {
        line: pos.line,
        col: pos.character,
    }
}

pub(crate) fn text_size_from_lsp_position(
    snapshot: &ServerSnapshot,
    file_id: FileId,
    pos: lsp_types::Position,
) -> anyhow::Result<Option<TextSize>> {
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(line_col) =
        line_index.to_utf8(WideEncoding::Utf16, wide_line_col_from_lsp_position(pos))
    else {
        return Ok(None);
    };
    Ok(line_index.offset(line_col))
}

pub(crate) fn text_range_from_lsp_range(
    snapshot: &ServerSnapshot,
    file_id: FileId,
    range: lsp_types::Range,
) -> anyhow::Result<Option<TextRange>> {
    let Some(start) = text_size_from_lsp_position(snapshot, file_id, range.start)? else {
        return Ok(None);
    };
    let Some(end) = text_size_from_lsp_position(snapshot, file_id, range.end)? else {
        return Ok(None);
    };
    Ok(Some(TextRange::new(start, end)))
}

pub(crate) fn lsp_position_from_text_size(
    pos: TextSize,
    line_index: &LineIndex,
) -> Option<lsp_types::Position> {
    let wide = line_index.to_wide(WideEncoding::Utf16, line_index.line_col(pos))?;
    Some(lsp_types::Position {
        line: wide.line,
        character: wide.col,
    })
}

pub(crate) fn lsp_semantic_tokens_from_native(
    tokens: Vec<SemanticToken>,
    line_index: &LineIndex,
) -> Vec<lsp_types::SemanticToken> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut prev_line = 0u32;
    let mut prev_start = 0u32;

    for token in tokens {
        let Some(range) = lsp_range_from_text_range(token.range, line_index) else {
            continue;
        };
        if range.start.line != range.end.line {
            continue;
        }
        let delta_line = range.start.line - prev_line;
        let delta_start = if delta_line == 0 {
            range.start.character - prev_start
        } else {
            range.start.character
        };
        let length = range.end.character - range.start.character;
        prev_line = range.start.line;
        prev_start = range.start.character;

        out.push(lsp_types::SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type: token.token_type as u32,
            token_modifiers_bitset: token.modifiers,
        });
    }

    out
}

pub(crate) fn lsp_workspace_edit_from_native(
    snapshot: &ServerSnapshot,
    edits: Vec<(FileId, Vec<pesto_ide::TextEdit>)>,
) -> anyhow::Result<lsp_types::WorkspaceEdit> {
    let versioned = snapshot.config.supports_document_changes();
    let mut documents = Vec::new();
    #[expect(clippy::mutable_key_type)]
    let mut changes: HashMap<lsp_types::Uri, Vec<lsp_types::TextEdit>> = HashMap::new();
    for (file_id, file_edits) in edits {
        // Dropping one unconvertible edit can leave a cross-file rename half applied.
        let line_index = snapshot
            .analysis_snapshot
            .line_index(file_id)?
            .ok_or_else(|| anyhow!("Missing document for workspace edit"))?;
        let uri = snapshot
            .document_manager
            .read()
            .uri(file_id)
            .ok_or_else(|| anyhow!("Invalid document URI"))?;
        let mut lsp_edits = Vec::with_capacity(file_edits.len());
        for edit in file_edits {
            let range = lsp_range_from_text_range(edit.range, line_index)
                .ok_or_else(|| anyhow!("Invalid edit range for {uri:?}"))?;
            lsp_edits.push(lsp_types::TextEdit {
                range,
                new_text: edit.new_text,
            });
        }
        if versioned {
            documents.push(lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri,
                    version: snapshot.open_versions.get(&file_id).copied(),
                },
                edits: lsp_edits.into_iter().map(lsp_types::OneOf::Left).collect(),
            });
        } else {
            changes.entry(uri).or_default().extend(lsp_edits);
        }
    }
    Ok(lsp_types::WorkspaceEdit {
        changes: (!versioned).then_some(changes),
        document_changes: versioned.then_some(lsp_types::DocumentChanges::Edits(documents)),
        ..Default::default()
    })
}

pub(crate) fn lsp_symbol_kind_from_native(kind: SymbolKind) -> lsp_types::SymbolKind {
    match kind {
        SymbolKind::File => lsp_types::SymbolKind::FILE,
        SymbolKind::Module => lsp_types::SymbolKind::MODULE,
        SymbolKind::Namespace => lsp_types::SymbolKind::NAMESPACE,
        SymbolKind::Package => lsp_types::SymbolKind::PACKAGE,
        SymbolKind::Class => lsp_types::SymbolKind::CLASS,
        SymbolKind::Method => lsp_types::SymbolKind::METHOD,
        SymbolKind::Property => lsp_types::SymbolKind::PROPERTY,
        SymbolKind::Field => lsp_types::SymbolKind::FIELD,
        SymbolKind::Constructor => lsp_types::SymbolKind::CONSTRUCTOR,
        SymbolKind::Enum => lsp_types::SymbolKind::ENUM,
        SymbolKind::Interface => lsp_types::SymbolKind::INTERFACE,
        SymbolKind::Function => lsp_types::SymbolKind::FUNCTION,
        SymbolKind::Variable => lsp_types::SymbolKind::VARIABLE,
        SymbolKind::Constant => lsp_types::SymbolKind::CONSTANT,
        SymbolKind::String => lsp_types::SymbolKind::STRING,
        SymbolKind::Number => lsp_types::SymbolKind::NUMBER,
        SymbolKind::Boolean => lsp_types::SymbolKind::BOOLEAN,
        SymbolKind::Array => lsp_types::SymbolKind::ARRAY,
        SymbolKind::Object => lsp_types::SymbolKind::OBJECT,
        SymbolKind::Key => lsp_types::SymbolKind::KEY,
        SymbolKind::Null => lsp_types::SymbolKind::NULL,
        SymbolKind::EnumMember => lsp_types::SymbolKind::ENUM_MEMBER,
        SymbolKind::Struct => lsp_types::SymbolKind::STRUCT,
        SymbolKind::Event => lsp_types::SymbolKind::EVENT,
        SymbolKind::Operator => lsp_types::SymbolKind::OPERATOR,
        SymbolKind::TypeParameter => lsp_types::SymbolKind::TYPE_PARAMETER,
    }
}

fn lsp_severity_from_native(severity: Severity) -> lsp_types::DiagnosticSeverity {
    match severity {
        Severity::Error => lsp_types::DiagnosticSeverity::ERROR,
        Severity::Warning => lsp_types::DiagnosticSeverity::WARNING,
        Severity::Info => lsp_types::DiagnosticSeverity::INFORMATION,
    }
}

#[expect(deprecated)]
pub(crate) fn lsp_document_symbol_from_native(
    DocumentSymbol {
        name,
        detail,
        kind,
        tags,
        range,
        selection_range,
        children,
    }: DocumentSymbol,
    line_index: &LineIndex,
) -> Option<lsp_types::DocumentSymbol> {
    Some(lsp_types::DocumentSymbol {
        name,
        detail,
        kind: lsp_symbol_kind_from_native(kind),
        tags: tags.map(|tags| {
            tags.into_iter()
                .map(|tag| match tag {
                    SymbolTag::Deprecated => lsp_types::SymbolTag::DEPRECATED,
                })
                .collect()
        }),
        range: lsp_range_from_text_range(range, line_index)?,
        selection_range: lsp_range_from_text_range(selection_range, line_index)?,
        children: children.map(|children| {
            children
                .into_iter()
                .filter_map(|child| lsp_document_symbol_from_native(child, line_index))
                .collect()
        }),
        deprecated: None,
    })
}

#[cfg(test)]
mod semantic_token_tests {
    use pesto_ide::SemanticTokenType;

    use super::*;

    #[test]
    fn semantic_tokens_utf16_deltas_after_astral_character_and_crlf() {
        let text = "\"😀\" + len(ctx)\r\n  value";
        let index = LineIndex::new(text);
        let token = |name: &str| {
            let start = text.find(name).unwrap();
            SemanticToken {
                range: TextRange::new((start as u32).into(), ((start + name.len()) as u32).into()),
                token_type: SemanticTokenType::Variable,
                modifiers: 0,
            }
        };
        let tokens = vec![token("len"), token("ctx"), token("value")];
        let wire = lsp_semantic_tokens_from_native(tokens, &index);
        let positions: Vec<_> = wire
            .iter()
            .map(|t| (t.delta_line, t.delta_start, t.length))
            .collect();
        assert_eq!(positions, [(0, 7, 3), (0, 4, 3), (1, 2, 5)]);
    }
}

#[cfg(test)]
mod file_uri_tests {
    use super::*;

    #[test]
    fn editor_locations_round_trip_through_literal_workspace_names() {
        for name in ["plain", "café #1", "literal%5B", "project [ab]", "a|b"] {
            let path = std::env::temp_dir().join(name).join("BUILD.bazel");
            let uri = url_from_path_buf(&path).unwrap_or_else(|| panic!("no URI for {path:?}"));
            assert_eq!(path_buf_from_url(&uri).unwrap(), path);
        }
    }
}
