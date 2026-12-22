use std::io::Write;
use std::process::Command;
use std::process::Stdio;

use anyhow::anyhow;
use pesto_bazel::APIContext;
use pesto_ide::CallHierarchyItem;
use pesto_ide::CodeActionKind;
use pesto_ide::CompletionItemKind;
use pesto_ide::CompletionMode::InsertText;
use pesto_ide::CompletionMode::TextEdit;
use pesto_ide::DocumentHighlightKind;
use pesto_ide::DocumentLinkTarget;
use pesto_ide::Edit;
use pesto_ide::FilePosition;
use pesto_ide::FoldingRangeKind;
use pesto_ide::InlayHintKind;
use pesto_ide::SelectionRange;

use crate::convert;
use crate::convert::path_buf_from_url;
use crate::extensions::ShowHirParams;
use crate::extensions::ShowSyntaxTreeParams;
use crate::extensions::VirtualDocumentParams;
use crate::server::ServerSnapshot;
use crate::utils::response_from_locations;
use crate::utils::response_from_locations_with_line_index;

fn offset_from_lsp_position(
    line_index: &line_index::LineIndex,
    pos: lsp_types::Position,
) -> Option<pesto_syntax::TextSize> {
    let line_col = line_index.to_utf8(
        line_index::WideEncoding::Utf16,
        line_index::WideLineCol {
            line: pos.line,
            col: pos.character,
        },
    )?;
    line_index.offset(line_col)
}

pub(crate) fn virtual_document(
    snapshot: &ServerSnapshot,
    params: VirtualDocumentParams,
) -> anyhow::Result<Option<String>> {
    let Some(virtual_path) = snapshot.virtual_path_for_uri(&params.uri) else {
        return Ok(None);
    };
    Ok(snapshot.analysis_snapshot.virtual_document(&virtual_path)?)
}

pub(crate) fn show_hir(snapshot: &ServerSnapshot, params: ShowHirParams) -> anyhow::Result<String> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(String::new());
    }
    let document_manager = snapshot.document_manager.read();
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = document_manager.lookup_by_path_buf(&path) else {
        return Ok(String::new());
    };
    let rendered_hir = snapshot.analysis_snapshot.show_hir(file_id)?;
    Ok(rendered_hir.unwrap_or_default())
}

pub(crate) fn show_syntax_tree(
    snapshot: &ServerSnapshot,
    params: ShowSyntaxTreeParams,
) -> anyhow::Result<String> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(String::new());
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(String::new());
    };
    let rendered_syntax_tree = snapshot.analysis_snapshot.show_syntax_tree(file_id)?;
    Ok(rendered_syntax_tree.unwrap_or_default())
}

pub(crate) fn goto_definition(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    goto_definition_impl(
        snapshot,
        params,
        snapshot.config.args.goto_definition_skip_re_exports,
    )
}

pub(crate) fn goto_declaration(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    goto_definition_impl(snapshot, params, true)
}

fn goto_definition_impl(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
    skip_re_exports: bool,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    let uri = &params.text_document_position_params.text_document.uri;
    if let Some(virtual_path) = snapshot.virtual_path_for_uri(uri) {
        let Some(contents) = snapshot
            .analysis_snapshot
            .virtual_document(&virtual_path)?
        else {
            return Ok(None);
        };
        let line_index = pesto_syntax::LineIndex::new(&contents);
        let Some(pos) =
            offset_from_lsp_position(&line_index, params.text_document_position_params.position)
        else {
            return Ok(None);
        };
        let locs = snapshot
            .analysis_snapshot
            .virtual_goto_definition(&virtual_path, pos)?
            .unwrap_or_default();
        return Ok(Some(response_from_locations_with_line_index(
            snapshot,
            &line_index,
            locs.into_iter(),
        )));
    }
    let path = path_buf_from_url(uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    let resp = response_from_locations(
        snapshot,
        file_id,
        snapshot
            .analysis_snapshot
            .goto_definition(FilePosition { file_id, pos }, skip_re_exports)?
            .unwrap_or_default()
            .into_iter(),
    );
    Ok(Some(resp))
}

pub(crate) fn find_references(
    snapshot: &ServerSnapshot,
    params: lsp_types::ReferenceParams,
) -> anyhow::Result<Option<Vec<lsp_types::Location>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position.position,
    )?
    else {
        return Ok(None);
    };
    let locations = snapshot
        .analysis_snapshot
        .find_references(
            FilePosition { file_id, pos },
            params.context.include_declaration,
        )?
        .unwrap_or_default();
    let mut resp = Vec::with_capacity(locations.len());
    for location in locations {
        let Some(line_index) = snapshot.analysis_snapshot.line_index(location.file_id)? else {
            continue;
        };
        let Some(range) = convert::lsp_range_from_text_range(location.range, line_index) else {
            continue;
        };
        let Some(uri) = convert::url_from_path_buf(
            snapshot
                .document_manager
                .read()
                .lookup_by_file_id(location.file_id),
        ) else {
            continue;
        };
        resp.push(lsp_types::Location { uri, range });
    }

    Ok(Some(resp))
}

pub(crate) fn completion(
    snapshot: &ServerSnapshot,
    params: lsp_types::CompletionParams,
) -> anyhow::Result<Option<lsp_types::CompletionResponse>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position.position,
    )?
    else {
        return Ok(None);
    };

    Ok(Some(
        snapshot
            .analysis_snapshot
            .completions(
                FilePosition { file_id, pos },
                params.context.and_then(|cx| cx.trigger_character),
                snapshot.config.has_snippet_support(),
            )?
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                let sort_text = Some(item.sort_text());
                let (insert_text, text_edit) = match item.mode {
                    Some(mode) => match mode {
                        InsertText(text) => (Some(text), None),
                        TextEdit(edit) => (
                            None,
                            Some(match edit {
                                Edit::TextEdit(edit) => {
                                    lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                                        range: convert::lsp_range_from_text_range(
                                            edit.range, line_index,
                                        )?,
                                        new_text: edit.new_text,
                                    })
                                }
                                Edit::InsertReplaceEdit(edit)
                                    if snapshot.config.has_insert_replace_support() =>
                                {
                                    lsp_types::CompletionTextEdit::InsertAndReplace(
                                        lsp_types::InsertReplaceEdit {
                                            new_text: edit.new_text,
                                            insert: convert::lsp_range_from_text_range(
                                                edit.insert,
                                                line_index,
                                            )?,
                                            replace: convert::lsp_range_from_text_range(
                                                edit.replace,
                                                line_index,
                                            )?,
                                        },
                                    )
                                }
                                Edit::InsertReplaceEdit(_) => return None,
                            }),
                        ),
                    },
                    None => (None, None),
                };

                let additional_text_edits: Vec<lsp_types::TextEdit> = item
                    .additional_text_edits
                    .into_iter()
                    .filter_map(|edit| {
                        Some(lsp_types::TextEdit {
                            range: convert::lsp_range_from_text_range(edit.range, line_index)?,
                            new_text: edit.new_text,
                        })
                    })
                    .collect();

                Some(lsp_types::CompletionItem {
                    label: item.label,
                    kind: Some(match item.kind {
                        CompletionItemKind::Function => lsp_types::CompletionItemKind::FUNCTION,
                        CompletionItemKind::Field => lsp_types::CompletionItemKind::FIELD,
                        CompletionItemKind::Variable => lsp_types::CompletionItemKind::VARIABLE,
                        CompletionItemKind::Class => lsp_types::CompletionItemKind::CLASS,
                        CompletionItemKind::Module => lsp_types::CompletionItemKind::MODULE,
                        CompletionItemKind::Keyword => lsp_types::CompletionItemKind::KEYWORD,
                        CompletionItemKind::File => lsp_types::CompletionItemKind::FILE,
                        CompletionItemKind::Folder => lsp_types::CompletionItemKind::FOLDER,
                        CompletionItemKind::Constant => lsp_types::CompletionItemKind::CONSTANT,
                    }),
                    sort_text,
                    insert_text,
                    insert_text_format: item
                        .is_snippet
                        .then_some(lsp_types::InsertTextFormat::SNIPPET),
                    text_edit,
                    additional_text_edits: (!additional_text_edits.is_empty())
                        .then_some(additional_text_edits),
                    filter_text: item.filter_text,
                    detail: item.detail,
                    documentation: item.documentation.map(to_markup_doc),
                    ..Default::default()
                })
            })
            .collect::<Vec<_>>()
            .into(),
    ))
}

pub(crate) fn hover(
    snapshot: &ServerSnapshot,
    params: lsp_types::HoverParams,
) -> anyhow::Result<Option<lsp_types::Hover>> {
    let uri = &params.text_document_position_params.text_document.uri;
    if let Some(virtual_path) = snapshot.virtual_path_for_uri(uri) {
        let Some(contents) = snapshot
            .analysis_snapshot
            .virtual_document(&virtual_path)?
        else {
            return Ok(None);
        };
        let line_index = pesto_syntax::LineIndex::new(&contents);
        let Some(pos) =
            offset_from_lsp_position(&line_index, params.text_document_position_params.position)
        else {
            return Ok(None);
        };
        return Ok(snapshot
            .analysis_snapshot
            .virtual_hover(&virtual_path, pos)?
            .map(|hover| lsp_types::Hover {
                contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                    kind: lsp_types::MarkupKind::Markdown,
                    value: hover.contents.value,
                }),
                range: hover
                    .range
                    .and_then(|r| convert::lsp_range_from_text_range(r, &line_index)),
            }));
    }
    let path = path_buf_from_url(uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    let line_index = snapshot.analysis_snapshot.line_index(file_id)?;
    Ok(snapshot
        .analysis_snapshot
        .hover(FilePosition { file_id, pos })?
        .map(|hover| lsp_types::Hover {
            contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                kind: lsp_types::MarkupKind::Markdown,
                value: hover.contents.value,
            }),
            range: hover
                .range
                .and_then(|r| convert::lsp_range_from_text_range(r, line_index?)),
        }))
}

pub(crate) fn signature_help(
    snapshot: &ServerSnapshot,
    params: lsp_types::SignatureHelpParams,
) -> anyhow::Result<Option<lsp_types::SignatureHelp>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position_params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position_params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .signature_help(FilePosition { file_id, pos })?
        .map(|help| lsp_types::SignatureHelp {
            signatures: help
                .signatures
                .into_iter()
                .map(|sig| lsp_types::SignatureInformation {
                    label: sig.label,
                    documentation: sig.documentation.map(to_markup_doc),
                    parameters: sig.parameters.map(|params| {
                        params
                            .into_iter()
                            .map(|param| lsp_types::ParameterInformation {
                                label: lsp_types::ParameterLabel::Simple(param.label),
                                documentation: param.documentation.map(to_markup_doc),
                            })
                            .collect()
                    }),
                    active_parameter: sig.active_parameter.map(|i| i as u32),
                })
                .collect(),
            active_signature: None,
            active_parameter: None,
        }))
}

pub(crate) fn document_symbols(
    snapshot: &ServerSnapshot,
    params: lsp_types::DocumentSymbolParams,
) -> anyhow::Result<Option<lsp_types::DocumentSymbolResponse>> {
    let uri = &params.text_document.uri;
    if let Some(virtual_path) = snapshot.virtual_path_for_uri(uri) {
        let Some(contents) = snapshot
            .analysis_snapshot
            .virtual_document(&virtual_path)?
        else {
            return Ok(None);
        };
        let line_index = pesto_syntax::LineIndex::new(&contents);
        return Ok(snapshot
            .analysis_snapshot
            .virtual_document_symbols(&virtual_path)?
            .map(|symbols| {
                symbols
                    .into_iter()
                    .filter_map(|symbol| {
                        convert::lsp_document_symbol_from_native(symbol, &line_index)
                    })
                    .collect::<Vec<_>>()
                    .into()
            }));
    }
    let path = path_buf_from_url(uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .document_symbols(file_id)?
        .map(|symbols| {
            symbols
                .into_iter()
                .filter_map(|symbol| convert::lsp_document_symbol_from_native(symbol, line_index))
                .collect::<Vec<_>>()
                .into()
        }))
}

pub(crate) fn document_highlight(
    snapshot: &ServerSnapshot,
    params: lsp_types::DocumentHighlightParams,
) -> anyhow::Result<Option<Vec<lsp_types::DocumentHighlight>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position_params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position_params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .document_highlight(FilePosition { file_id, pos })?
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

pub(crate) fn prepare_rename(
    snapshot: &ServerSnapshot,
    params: lsp_types::TextDocumentPositionParams,
) -> anyhow::Result<Option<lsp_types::PrepareRenameResponse>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(snapshot, file_id, params.position)?
    else {
        return Ok(None);
    };
    let Some((range, placeholder)) = snapshot
        .analysis_snapshot
        .prepare_rename(FilePosition { file_id, pos })?
    else {
        return Ok(None);
    };
    let Some(range) = convert::lsp_range_from_text_range(range, line_index) else {
        return Ok(None);
    };
    Ok(Some(
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder },
    ))
}

pub(crate) fn rename(
    snapshot: &ServerSnapshot,
    params: lsp_types::RenameParams,
) -> anyhow::Result<Option<lsp_types::WorkspaceEdit>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position.position,
    )?
    else {
        return Ok(None);
    };
    let edits = match snapshot
        .analysis_snapshot
        .rename(FilePosition { file_id, pos }, &params.new_name)?
    {
        Ok(Some(edits)) => edits,
        Ok(None) => return Ok(None),
        Err(msg) => return Err(anyhow!("{msg}")),
    };
    Ok(Some(convert::lsp_workspace_edit_from_native(
        snapshot, edits,
    )?))
}

pub(crate) fn inlay_hints(
    snapshot: &ServerSnapshot,
    params: lsp_types::InlayHintParams,
) -> anyhow::Result<Option<Vec<lsp_types::InlayHint>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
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
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(tokens) = snapshot.analysis_snapshot.semantic_tokens(file_id, None)? else {
        return Ok(None);
    };
    Ok(Some(lsp_types::SemanticTokensResult::Tokens(
        lsp_types::SemanticTokens {
            result_id: None,
            data: convert::lsp_semantic_tokens_from_native(tokens, line_index),
        },
    )))
}

pub(crate) fn semantic_tokens_range(
    snapshot: &ServerSnapshot,
    params: lsp_types::SemanticTokensRangeParams,
) -> anyhow::Result<Option<lsp_types::SemanticTokensRangeResult>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(range) = convert::text_range_from_lsp_range(snapshot, file_id, params.range)? else {
        return Ok(None);
    };
    let Some(tokens) = snapshot
        .analysis_snapshot
        .semantic_tokens(file_id, Some(range))?
    else {
        return Ok(None);
    };
    Ok(Some(lsp_types::SemanticTokensRangeResult::Tokens(
        lsp_types::SemanticTokens {
            result_id: None,
            data: convert::lsp_semantic_tokens_from_native(tokens, line_index),
        },
    )))
}

pub(crate) fn folding_ranges(
    snapshot: &ServerSnapshot,
    params: lsp_types::FoldingRangeParams,
) -> anyhow::Result<Option<Vec<lsp_types::FoldingRange>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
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

    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let mut positions = Vec::with_capacity(params.positions.len());
    for pos in params.positions {
        let Some(offset) = convert::text_size_from_lsp_position(snapshot, file_id, pos)? else {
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
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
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
                        DocumentLinkTarget::FileId(id) => convert::url_from_path_buf(
                            snapshot.document_manager.read().lookup_by_file_id(id),
                        )?,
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

pub(crate) fn code_actions(
    snapshot: &ServerSnapshot,
    params: lsp_types::CodeActionParams,
) -> anyhow::Result<Option<lsp_types::CodeActionResponse>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(range) = convert::text_range_from_lsp_range(snapshot, file_id, params.range)? else {
        return Ok(None);
    };
    let Some(actions) = snapshot.analysis_snapshot.code_actions(file_id, range)? else {
        return Ok(None);
    };
    let mut resp = Vec::with_capacity(actions.len());
    for action in actions {
        let edit = convert::lsp_workspace_edit_from_native(snapshot, action.edits)?;
        resp.push(lsp_types::CodeActionOrCommand::CodeAction(
            lsp_types::CodeAction {
                title: action.title,
                kind: Some(match action.kind {
                    CodeActionKind::QuickFix => lsp_types::CodeActionKind::QUICKFIX,
                    CodeActionKind::SourceOrganizeImports => {
                        lsp_types::CodeActionKind::SOURCE_ORGANIZE_IMPORTS
                    }
                }),
                edit: Some(edit),
                ..Default::default()
            },
        ));
    }
    Ok(Some(resp))
}

pub(crate) fn goto_type_definition(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    let uri = &params.text_document_position_params.text_document.uri;
    if let Some(virtual_path) = snapshot.virtual_path_for_uri(uri) {
        let Some(contents) = snapshot
            .analysis_snapshot
            .virtual_document(&virtual_path)?
        else {
            return Ok(None);
        };
        let line_index = pesto_syntax::LineIndex::new(&contents);
        let Some(pos) =
            offset_from_lsp_position(&line_index, params.text_document_position_params.position)
        else {
            return Ok(None);
        };
        let locs = snapshot
            .analysis_snapshot
            .virtual_goto_definition(&virtual_path, pos)?
            .unwrap_or_default();
        return Ok(Some(response_from_locations_with_line_index(
            snapshot,
            &line_index,
            locs.into_iter(),
        )));
    }
    let path = path_buf_from_url(uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    let resp = response_from_locations(
        snapshot,
        file_id,
        snapshot
            .analysis_snapshot
            .goto_type_definition(FilePosition { file_id, pos })?
            .unwrap_or_default()
            .into_iter(),
    );
    Ok(Some(resp))
}

pub(crate) fn workspace_symbols(
    snapshot: &ServerSnapshot,
    params: lsp_types::WorkspaceSymbolParams,
) -> anyhow::Result<Option<lsp_types::WorkspaceSymbolResponse>> {
    let symbols = snapshot.analysis_snapshot.workspace_symbols(params.query)?;
    let mut lsp_symbols = Vec::with_capacity(symbols.len());
    for sym in symbols {
        let Some(line_index) = snapshot
            .analysis_snapshot
            .line_index(sym.location.file_id)?
        else {
            continue;
        };
        let Some(range) = convert::lsp_range_from_text_range(sym.location.range, line_index) else {
            continue;
        };
        let Some(uri) = convert::url_from_path_buf(
            snapshot
                .document_manager
                .read()
                .lookup_by_file_id(sym.location.file_id),
        ) else {
            continue;
        };
        lsp_symbols.push(lsp_types::WorkspaceSymbol {
            name: sym.name,
            kind: convert::lsp_symbol_kind_from_native(sym.kind),
            tags: None,
            container_name: sym.container_name,
            location: lsp_types::OneOf::Left(lsp_types::Location { uri, range }),
            data: None,
        });
    }
    Ok(Some(lsp_types::WorkspaceSymbolResponse::Nested(
        lsp_symbols,
    )))
}

pub(crate) fn formatting(
    snapshot: &ServerSnapshot,
    params: lsp_types::DocumentFormattingParams,
) -> anyhow::Result<Option<Vec<lsp_types::TextEdit>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let (file_id, contents, api_context) = {
        let dm = snapshot.document_manager.read();
        let Some(file_id) = dm.lookup_by_path_buf(&path) else {
            return Ok(None);
        };
        let Some(doc) = dm.get(file_id) else {
            return Ok(None);
        };
        let api_context = doc.info.api_context.clone();
        (file_id, doc.contents.clone(), api_context)
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };

    let file_type = match api_context {
        APIContext::Build => "build",
        APIContext::Bzl | APIContext::Scl | APIContext::Prelude => "bzl",
        APIContext::Module => "module",
        APIContext::Workspace => "workspace",
        APIContext::Bazelrc | APIContext::Bazeliskrc => return Ok(None),
        _ => "default",
    };

    let buildifier_bin = snapshot
        .config
        .args
        .buildifier_path
        .as_deref()
        .unwrap_or("buildifier");
    let mut child = match Command::new(buildifier_bin)
        .args(["-type", file_type, "-path", &path.to_string_lossy()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(contents.as_bytes());
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let formatted = String::from_utf8(output.stdout)?;
    if formatted == contents {
        return Ok(Some(Vec::new()));
    }
    let end_offset = pesto_syntax::TextSize::from(contents.len() as u32);
    let Some(end) = convert::lsp_position_from_text_size(end_offset, line_index) else {
        return Ok(None);
    };
    Ok(Some(vec![lsp_types::TextEdit {
        range: lsp_types::Range {
            start: lsp_types::Position {
                line: 0,
                character: 0,
            },
            end,
        },
        new_text: formatted,
    }]))
}

fn lsp_call_hierarchy_item_from_native(
    snapshot: &ServerSnapshot,
    item: CallHierarchyItem,
) -> anyhow::Result<Option<lsp_types::CallHierarchyItem>> {
    let Some(line_index) = snapshot.analysis_snapshot.line_index(item.file_id)? else {
        return Ok(None);
    };
    let Some(range) = convert::lsp_range_from_text_range(item.range, line_index) else {
        return Ok(None);
    };
    let Some(selection_range) =
        convert::lsp_range_from_text_range(item.selection_range, line_index)
    else {
        return Ok(None);
    };
    let Some(uri) = convert::url_from_path_buf(
        snapshot
            .document_manager
            .read()
            .lookup_by_file_id(item.file_id),
    ) else {
        return Ok(None);
    };
    Ok(Some(lsp_types::CallHierarchyItem {
        name: item.name,
        kind: convert::lsp_symbol_kind_from_native(item.kind),
        tags: None,
        detail: item.detail,
        uri,
        range,
        selection_range,
        data: None,
    }))
}

pub(crate) fn prepare_call_hierarchy(
    snapshot: &ServerSnapshot,
    params: lsp_types::CallHierarchyPrepareParams,
) -> anyhow::Result<Option<Vec<lsp_types::CallHierarchyItem>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position_params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position_params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    let Some(items) = snapshot
        .analysis_snapshot
        .prepare_call_hierarchy(FilePosition { file_id, pos })?
    else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(lsp_item) = lsp_call_hierarchy_item_from_native(snapshot, item)? {
            out.push(lsp_item);
        }
    }
    Ok(Some(out))
}

pub(crate) fn incoming_calls(
    snapshot: &ServerSnapshot,
    params: lsp_types::CallHierarchyIncomingCallsParams,
) -> anyhow::Result<Option<Vec<lsp_types::CallHierarchyIncomingCall>>> {
    if snapshot.virtual_path_for_uri(&params.item.uri).is_some() {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.item.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(pos) =
        convert::text_size_from_lsp_position(snapshot, file_id, params.item.selection_range.start)?
    else {
        return Ok(None);
    };
    let Some(calls) = snapshot
        .analysis_snapshot
        .incoming_calls(FilePosition { file_id, pos })?
    else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        let from_file_id = call.from.file_id;
        let Some(from) = lsp_call_hierarchy_item_from_native(snapshot, call.from)? else {
            continue;
        };
        let Some(line_index) = snapshot.analysis_snapshot.line_index(from_file_id)? else {
            continue;
        };
        let from_ranges = call
            .from_ranges
            .into_iter()
            .filter_map(|r| convert::lsp_range_from_text_range(r, line_index))
            .collect();
        out.push(lsp_types::CallHierarchyIncomingCall { from, from_ranges });
    }
    Ok(Some(out))
}

pub(crate) fn outgoing_calls(
    snapshot: &ServerSnapshot,
    params: lsp_types::CallHierarchyOutgoingCallsParams,
) -> anyhow::Result<Option<Vec<lsp_types::CallHierarchyOutgoingCall>>> {
    if snapshot.virtual_path_for_uri(&params.item.uri).is_some() {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.item.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(pos) =
        convert::text_size_from_lsp_position(snapshot, file_id, params.item.selection_range.start)?
    else {
        return Ok(None);
    };
    let Some(calls) = snapshot
        .analysis_snapshot
        .outgoing_calls(FilePosition { file_id, pos })?
    else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        let Some(to) = lsp_call_hierarchy_item_from_native(snapshot, call.to)? else {
            continue;
        };
        let from_ranges = call
            .from_ranges
            .into_iter()
            .filter_map(|r| convert::lsp_range_from_text_range(r, line_index))
            .collect();
        out.push(lsp_types::CallHierarchyOutgoingCall { to, from_ranges });
    }
    Ok(Some(out))
}

pub(crate) fn code_lens(
    snapshot: &ServerSnapshot,
    params: lsp_types::CodeLensParams,
) -> anyhow::Result<Option<Vec<lsp_types::CodeLens>>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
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

pub(crate) fn linked_editing_range(
    snapshot: &ServerSnapshot,
    params: lsp_types::LinkedEditingRangeParams,
) -> anyhow::Result<Option<lsp_types::LinkedEditingRanges>> {
    if snapshot
        .virtual_path_for_uri(&params.text_document_position_params.text_document.uri)
        .is_some()
    {
        return Ok(None);
    }
    let path = path_buf_from_url(&params.text_document_position_params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    let Some(line_index) = snapshot.analysis_snapshot.line_index(file_id)? else {
        return Ok(None);
    };
    let Some(pos) = convert::text_size_from_lsp_position(
        snapshot,
        file_id,
        params.text_document_position_params.position,
    )?
    else {
        return Ok(None);
    };
    let Some(ranges) = snapshot
        .analysis_snapshot
        .linked_editing_ranges(FilePosition { file_id, pos })?
    else {
        return Ok(None);
    };
    let lsp_ranges = ranges
        .into_iter()
        .filter_map(|r| convert::lsp_range_from_text_range(r, line_index))
        .collect();
    Ok(Some(lsp_types::LinkedEditingRanges {
        ranges: lsp_ranges,
        word_pattern: None,
    }))
}

pub(crate) fn will_rename_files(
    snapshot: &ServerSnapshot,
    params: lsp_types::RenameFilesParams,
) -> anyhow::Result<Option<lsp_types::WorkspaceEdit>> {
    let dm = snapshot.document_manager.read();
    let mut renames = Vec::new();
    for file_rename in params.files {
        let Ok(old_uri) = file_rename.old_uri.parse::<lsp_types::Uri>() else {
            continue;
        };
        let Ok(new_uri) = file_rename.new_uri.parse::<lsp_types::Uri>() else {
            continue;
        };
        let (Ok(old_path), Ok(new_path)) =
            (path_buf_from_url(&old_uri), path_buf_from_url(&new_uri))
        else {
            continue;
        };
        if let (Some(old_label), Some(new_label)) =
            (dm.label_for_path(&old_path), dm.label_for_path(&new_path))
        {
            renames.push((old_label, new_label));
        }
    }
    drop(dm);
    if renames.is_empty() {
        return Ok(None);
    }
    let edits = snapshot.analysis_snapshot.will_rename_files(renames)?;
    if edits.is_empty() {
        return Ok(None);
    }
    Ok(Some(convert::lsp_workspace_edit_from_native(
        snapshot, edits,
    )?))
}

pub(crate) fn execute_command(
    snapshot: &ServerSnapshot,
    params: lsp_types::ExecuteCommandParams,
) -> anyhow::Result<Option<serde_json::Value>> {
    match params.command.as_str() {
        "pesto.gotoBazelRules" => {
            let Some(uri_str) = params.arguments.first().and_then(|v| v.as_str()) else {
                return Ok(Some(serde_json::Value::Array(Vec::new())));
            };
            let uri: lsp_types::Uri = uri_str.parse()?;
            let path = path_buf_from_url(&uri)?;
            let locations = find_bazel_rules_for_file(snapshot, &path);
            Ok(Some(serde_json::to_value(locations)?))
        }
        _ => Ok(None),
    }
}

pub(crate) fn find_bazel_rules_for_file(
    snapshot: &ServerSnapshot,
    target_path: &std::path::Path,
) -> Vec<lsp_types::Location> {
    use pesto_syntax::ast;
    use pesto_syntax::ast::AstNode;
    use pesto_syntax::ast::AstToken;

    let mut same_pkg_candidates = std::collections::HashSet::new();
    let mut global_candidates = std::collections::HashSet::new();

    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string);
    if let Some(name) = &file_name {
        same_pkg_candidates.insert(name.clone());
        same_pkg_candidates.insert(format!(":{name}"));
    }

    let mut pkg_build_path: Option<std::path::PathBuf> = None;
    for ancestor in target_path.ancestors().skip(1) {
        if let Ok(entries) = std::fs::read_dir(ancestor) {
            let build_entry = entries.flatten().find(|entry| {
                entry.file_type().is_ok_and(|ft| ft.is_file())
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(pesto_bazel::is_build_file_name)
            });
            if let Some(build_entry) = build_entry {
                pkg_build_path = Some(build_entry.path());
                if let Ok(rel) = target_path.strip_prefix(ancestor) {
                    let rel_str = rel
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/");
                    same_pkg_candidates.insert(rel_str.clone());
                    same_pkg_candidates.insert(format!(":{rel_str}"));
                    if let Ok(Some((ws_root, _))) = pesto_bazel::resolve_workspace(ancestor)
                        && let Ok(pkg_rel) = ancestor.strip_prefix(&ws_root)
                    {
                        let pkg_str = pkg_rel
                            .to_string_lossy()
                            .replace(std::path::MAIN_SEPARATOR, "/");
                        global_candidates.insert(format!("//{pkg_str}:{rel_str}"));
                    }
                }
                break;
            }
        }
    }

    let mut build_files: Vec<(std::path::PathBuf, String, bool)> = Vec::new();
    let mut seen_paths = std::collections::HashSet::new();
    let indexed = snapshot.document_manager.read().indexed_build_files();
    for (_id, path, contents) in indexed {
        let is_same_pkg = pkg_build_path.as_deref() == Some(path.as_path());
        if seen_paths.insert(path.clone()) {
            build_files.push((path, contents, is_same_pkg));
        }
    }
    if let Some(path) = pkg_build_path
        && seen_paths.insert(path.clone())
        && let Ok(contents) = std::fs::read_to_string(&path)
    {
        build_files.push((path, contents, true));
    }

    let mut locations = Vec::new();
    let mut seen_locs = std::collections::HashSet::new();

    for (build_path, contents, is_same_pkg) in build_files {
        let Some(uri) = convert::url_from_path_buf(build_path.clone()) else {
            continue;
        };
        let parse = pesto_syntax::parse_module(&contents, &mut |_| {});
        let Some(module) = ast::Module::cast(parse.syntax()) else {
            continue;
        };
        let line_index = pesto_syntax::LineIndex::new(&contents);
        for stmt in module.statements() {
            let ast::Statement::Expr(ast::Expression::Call(call)) = stmt else {
                continue;
            };
            let Some(args) = call.arguments() else {
                continue;
            };
            let matches_ref = args
                .syntax()
                .descendants_with_tokens()
                .filter_map(pesto_syntax::SyntaxElement::into_token)
                .filter_map(ast::String::cast)
                .filter_map(|s| s.value())
                .any(|val| {
                    let s = val.as_ref();
                    global_candidates.contains(s)
                        || (is_same_pkg && same_pkg_candidates.contains(s))
                });
            if matches_ref {
                let target_range = call
                    .callee()
                    .map_or_else(|| call.syntax().text_range(), |c| c.syntax().text_range());
                if let Some(range) = convert::lsp_range_from_text_range(target_range, &line_index) {
                    let key = (build_path.clone(), range.start.line, range.start.character);
                    if seen_locs.insert(key) {
                        locations.push(lsp_types::Location {
                            uri: uri.clone(),
                            range,
                        });
                    }
                }
            }
        }
    }

    locations
}

fn to_markup_doc(doc: String) -> lsp_types::Documentation {
    lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
        kind: lsp_types::MarkupKind::Markdown,
        value: doc,
    })
}
