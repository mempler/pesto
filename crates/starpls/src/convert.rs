use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::anyhow;
use line_index::LineIndex;
use line_index::WideEncoding;
use line_index::WideLineCol;
use starpls_common::Diagnostic;
use starpls_common::DiagnosticTag;
use starpls_common::FileId;
use starpls_common::Severity;
use starpls_ide::DocumentSymbol;
use starpls_ide::SemanticToken;
use starpls_ide::SymbolKind;
use starpls_ide::SymbolTag;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::server::ServerSnapshot;

pub(crate) fn path_buf_from_url(uri: &lsp_types::Uri) -> anyhow::Result<PathBuf> {
    url::Url::parse(uri.as_str())
        .map_err(|err| anyhow!("invalid url {}: {}", uri.as_str(), err))?
        .to_file_path()
        .map_err(|_| anyhow!("url is not a file: {}", uri.as_str()))
}

pub(crate) fn url_from_path_buf(path: impl AsRef<Path>) -> Option<lsp_types::Uri> {
    url::Url::from_file_path(path).ok()?.as_str().parse().ok()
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
        source: Some("starpls".to_string()),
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
    let line_index = match snapshot.analysis_snapshot.line_index(file_id)? {
        Some(line_index) => line_index,
        None => return Ok(None),
    };
    let line_col =
        match line_index.to_utf8(WideEncoding::Utf16, wide_line_col_from_lsp_position(pos)) {
            Some(line_col) => line_col,
            None => return Ok(None),
        };
    Ok(line_index.offset(line_col))
}

pub(crate) fn text_range_from_lsp_range(
    snapshot: &ServerSnapshot,
    file_id: FileId,
    range: lsp_types::Range,
) -> anyhow::Result<Option<TextRange>> {
    let start = match text_size_from_lsp_position(snapshot, file_id, range.start)? {
        Some(start) => start,
        None => return Ok(None),
    };
    let end = match text_size_from_lsp_position(snapshot, file_id, range.end)? {
        Some(end) => end,
        None => return Ok(None),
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
    edits: Vec<(FileId, Vec<starpls_ide::TextEdit>)>,
) -> anyhow::Result<lsp_types::WorkspaceEdit> {
    #[allow(clippy::mutable_key_type)]
    let mut changes: HashMap<lsp_types::Uri, Vec<lsp_types::TextEdit>> = HashMap::new();
    for (file_id, file_edits) in edits {
        let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
            continue;
        };
        let path = snapshot.document_manager.read().lookup_by_file_id(file_id);
        let Some(uri) = url_from_path_buf(path) else {
            continue;
        };
        let lsp_edits: Vec<_> = file_edits
            .into_iter()
            .filter_map(|edit| {
                Some(lsp_types::TextEdit {
                    range: lsp_range_from_text_range(edit.range, line_index)?,
                    new_text: edit.new_text,
                })
            })
            .collect();
        changes.entry(uri).or_default().extend(lsp_edits);
    }

    Ok(lsp_types::WorkspaceEdit {
        changes: Some(changes),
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

#[allow(deprecated)]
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
