//! Completion and signature responses with client-specific edit support.

use line_index::LineIndex;
use pesto_ide::CompletionItemKind;
use pesto_ide::CompletionMode;
use pesto_ide::Edit;

use super::file_position;
use crate::convert;
use crate::server::ServerSnapshot;

pub(crate) fn completion(
    snapshot: &ServerSnapshot,
    params: lsp_types::CompletionParams,
) -> anyhow::Result<Option<lsp_types::CompletionResponse>> {
    let Some((position, line_index)) = file_position(snapshot, &params.text_document_position)?
    else {
        return Ok(None);
    };
    let candidates = snapshot
        .analysis_snapshot
        .completions(
            position,
            params.context.and_then(|cx| cx.trigger_character),
            snapshot.config.client.snippets,
        )?
        .unwrap_or_default();
    let insert_replace = snapshot.config.client.insert_replace;
    let items = candidates
        .into_iter()
        .filter_map(|item| completion_item(item, line_index, insert_replace))
        .collect::<Vec<_>>();
    Ok(Some(items.into()))
}

fn lsp_edit(edit: pesto_ide::TextEdit, lines: &LineIndex) -> Option<lsp_types::TextEdit> {
    Some(lsp_types::TextEdit {
        range: convert::lsp_range_from_text_range(edit.range, lines)?,
        new_text: edit.new_text,
    })
}

fn completion_item(
    item: pesto_ide::CompletionItem,
    lines: &LineIndex,
    insert_replace: bool,
) -> Option<lsp_types::CompletionItem> {
    let sort_text = Some(item.sort_text());
    let (insert_text, text_edit) = match item.mode {
        Some(CompletionMode::InsertText(text)) => (Some(text), None),
        Some(CompletionMode::TextEdit(edit)) => {
            let edit = match edit {
                Edit::TextEdit(edit) => lsp_types::CompletionTextEdit::Edit(lsp_edit(edit, lines)?),
                Edit::InsertReplaceEdit(edit) if insert_replace => {
                    lsp_types::CompletionTextEdit::InsertAndReplace(lsp_types::InsertReplaceEdit {
                        new_text: edit.new_text,
                        insert: convert::lsp_range_from_text_range(edit.insert, lines)?,
                        replace: convert::lsp_range_from_text_range(edit.replace, lines)?,
                    })
                }
                Edit::InsertReplaceEdit(_) => return None,
            };
            (None, Some(edit))
        }
        None => (None, None),
    };
    let additional_text_edits: Vec<_> = item
        .additional_text_edits
        .into_iter()
        .filter_map(|edit| lsp_edit(edit, lines))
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
        additional_text_edits: (!additional_text_edits.is_empty()).then_some(additional_text_edits),
        filter_text: item.filter_text,
        detail: item.detail,
        documentation: item.documentation.map(to_markup_doc),
        ..Default::default()
    })
}

pub(crate) fn signature_help(
    snapshot: &ServerSnapshot,
    params: lsp_types::SignatureHelpParams,
) -> anyhow::Result<Option<lsp_types::SignatureHelp>> {
    let Some((position, _)) = file_position(snapshot, &params.text_document_position_params)?
    else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .signature_help(position)?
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

fn to_markup_doc(doc: String) -> lsp_types::Documentation {
    lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
        kind: lsp_types::MarkupKind::Markdown,
        value: doc,
    })
}
