//! Features displayed on a file's text, from syntax colouring to code lenses.

use pesto_ide::DocumentHighlightKind;
use pesto_ide::DocumentLinkTarget;
use pesto_ide::FoldingRangeKind;
use pesto_ide::InlayHintKind;
use pesto_ide::SelectionRange;

use super::file_id;
use super::file_position;
use super::file_with_lines;
use super::offset_from_lsp_position;
use crate::convert;
use crate::server::ServerSnapshot;

pub(crate) fn document_highlight(
    snapshot: &ServerSnapshot,
    params: lsp_types::DocumentHighlightParams,
) -> anyhow::Result<Option<Vec<lsp_types::DocumentHighlight>>> {
    let Some((position, line_index)) =
        file_position(snapshot, &params.text_document_position_params)?
    else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .document_highlight(position)?
        .map(|highlights| {
            highlights
                .into_iter()
                .filter_map(|h| {
                    Some(lsp_types::DocumentHighlight {
                        range: convert::lsp_range_from_text_range(h.range, line_index)?,
                        kind: Some(match h.kind {
                            DocumentHighlightKind::Text => lsp_types::DocumentHighlightKind::TEXT,
                            DocumentHighlightKind::Read => lsp_types::DocumentHighlightKind::READ,
                            DocumentHighlightKind::Write => lsp_types::DocumentHighlightKind::WRITE,
                        }),
                    })
                })
                .collect()
        }))
}

pub(crate) fn inlay_hints(
    snapshot: &ServerSnapshot,
    params: lsp_types::InlayHintParams,
) -> anyhow::Result<Option<Vec<lsp_types::InlayHint>>> {
    let Some((file_id, line_index)) = file_with_lines(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    let Some(range) = convert::text_range_from_lsp_range(snapshot, file_id, params.range)? else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .inlay_hints(file_id, range)?
        .map(|hints| {
            hints
                .into_iter()
                .filter_map(|hint| {
                    Some(lsp_types::InlayHint {
                        position: convert::lsp_position_from_text_size(hint.position, line_index)?,
                        label: lsp_types::InlayHintLabel::String(hint.label),
                        kind: Some(match hint.kind {
                            InlayHintKind::Type => lsp_types::InlayHintKind::TYPE,
                            InlayHintKind::Parameter => lsp_types::InlayHintKind::PARAMETER,
                        }),
                        text_edits: None,
                        tooltip: None,
                        padding_left: Some(hint.padding_left),
                        padding_right: Some(hint.padding_right),
                        data: None,
                    })
                })
                .collect()
        }))
}

pub(crate) fn semantic_tokens_full(
    snapshot: &ServerSnapshot,
    params: lsp_types::SemanticTokensParams,
) -> anyhow::Result<Option<lsp_types::SemanticTokensResult>> {
    Ok(semantic_tokens(snapshot, &params.text_document.uri, None)?
        .map(lsp_types::SemanticTokensResult::Tokens))
}

pub(crate) fn semantic_tokens_range(
    snapshot: &ServerSnapshot,
    params: lsp_types::SemanticTokensRangeParams,
) -> anyhow::Result<Option<lsp_types::SemanticTokensRangeResult>> {
    Ok(
        semantic_tokens(snapshot, &params.text_document.uri, Some(params.range))?
            .map(lsp_types::SemanticTokensRangeResult::Tokens),
    )
}

fn semantic_tokens(
    snapshot: &ServerSnapshot,
    uri: &lsp_types::Uri,
    range: Option<lsp_types::Range>,
) -> anyhow::Result<Option<lsp_types::SemanticTokens>> {
    let Some((file_id, line_index)) = file_with_lines(snapshot, uri)? else {
        return Ok(None);
    };
    let range = match range {
        Some(range) => {
            let Some(range) = convert::text_range_from_lsp_range(snapshot, file_id, range)? else {
                return Ok(None);
            };
            Some(range)
        }
        None => None,
    };
    Ok(snapshot
        .analysis_snapshot
        .semantic_tokens(file_id, range)?
        .map(|tokens| lsp_types::SemanticTokens {
            result_id: None,
            data: convert::lsp_semantic_tokens_from_native(tokens, line_index),
        }))
}

pub(crate) fn folding_ranges(
    snapshot: &ServerSnapshot,
    params: lsp_types::FoldingRangeParams,
) -> anyhow::Result<Option<Vec<lsp_types::FoldingRange>>> {
    let Some(file_id) = file_id(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .folding_ranges(file_id)?
        .map(|ranges| {
            ranges
                .into_iter()
                .map(|r| lsp_types::FoldingRange {
                    start_line: r.start_line,
                    start_character: None,
                    end_line: r.end_line,
                    end_character: None,
                    kind: r.kind.map(|kind| match kind {
                        FoldingRangeKind::Comment => lsp_types::FoldingRangeKind::Comment,
                        FoldingRangeKind::Imports => lsp_types::FoldingRangeKind::Imports,
                        FoldingRangeKind::Region => lsp_types::FoldingRangeKind::Region,
                    }),
                    collapsed_text: None,
                })
                .collect()
        }))
}

pub(crate) fn selection_ranges(
    snapshot: &ServerSnapshot,
    params: lsp_types::SelectionRangeParams,
) -> anyhow::Result<Option<Vec<lsp_types::SelectionRange>>> {
    fn convert_sel(
        sel: SelectionRange,
        line_index: &line_index::LineIndex,
    ) -> Option<lsp_types::SelectionRange> {
        Some(lsp_types::SelectionRange {
            range: convert::lsp_range_from_text_range(sel.range, line_index)?,
            parent: sel
                .parent
                .and_then(|p| convert_sel(*p, line_index))
                .map(Box::new),
        })
    }

    let Some((file_id, line_index)) = file_with_lines(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    let mut positions = Vec::with_capacity(params.positions.len());
    for pos in params.positions {
        let Some(offset) = offset_from_lsp_position(line_index, pos) else {
            return Ok(None);
        };
        positions.push(offset);
    }

    Ok(snapshot
        .analysis_snapshot
        .selection_ranges(file_id, positions)?
        .map(|ranges| {
            ranges
                .into_iter()
                .filter_map(|sel| convert_sel(sel, line_index))
                .collect()
        }))
}

pub(crate) fn document_links(
    snapshot: &ServerSnapshot,
    params: lsp_types::DocumentLinkParams,
) -> anyhow::Result<Option<Vec<lsp_types::DocumentLink>>> {
    let Some((file_id, line_index)) = file_with_lines(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .document_links(file_id)?
        .map(|links| {
            links
                .into_iter()
                .filter_map(|link| {
                    let target = match link.target {
                        DocumentLinkTarget::Path(path) => convert::url_from_path_buf(path)?,
                        DocumentLinkTarget::FileId(id) => {
                            snapshot.document_manager.read().uri(id)?
                        }
                        DocumentLinkTarget::Position(position) => {
                            let uri = snapshot.document_manager.read().uri(position.file_id)?;
                            let index = snapshot
                                .analysis_snapshot
                                .line_index(position.file_id)
                                .ok()??;
                            let p = convert::lsp_position_from_text_size(position.pos, index)?;
                            // VS Code file fragments use one-based line and column numbers.
                            format!("{}#L{},{}", uri.as_str(), p.line + 1, p.character + 1)
                                .parse()
                                .ok()?
                        }
                    };
                    Some(lsp_types::DocumentLink {
                        range: convert::lsp_range_from_text_range(link.range, line_index)?,
                        target: Some(target),
                        tooltip: link.tooltip,
                        data: None,
                    })
                })
                .collect()
        }))
}

pub(crate) fn code_lens(
    snapshot: &ServerSnapshot,
    params: lsp_types::CodeLensParams,
) -> anyhow::Result<Option<Vec<lsp_types::CodeLens>>> {
    let Some((file_id, line_index)) = file_with_lines(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .code_lens(file_id)?
        .map(|lenses| {
            lenses
                .into_iter()
                .filter_map(|lens| {
                    Some(lsp_types::CodeLens {
                        range: convert::lsp_range_from_text_range(lens.range, line_index)?,
                        command: Some(lsp_types::Command {
                            title: lens.title,
                            command: lens.command,
                            arguments: Some(
                                lens.arguments
                                    .into_iter()
                                    .map(serde_json::Value::String)
                                    .collect(),
                            ),
                        }),
                        data: None,
                    })
                })
                .collect()
        }))
}
