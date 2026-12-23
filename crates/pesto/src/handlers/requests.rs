//! LSP request entry points. File-only operations reject generated builtins
//! here. Navigation can also use their generated contents and line indexes.

use line_index::LineIndex;
use pesto_common::FileId;
use pesto_ide::FilePosition;

use crate::convert::path_buf_from_url;
use crate::extensions::ShowHirParams;
use crate::extensions::ShowSyntaxTreeParams;
use crate::extensions::VirtualDocumentParams;
use crate::server::ServerSnapshot;

mod completion;
mod document;
mod edits;
mod hierarchy;
mod navigation;

pub(crate) use completion::completion;
pub(crate) use completion::signature_help;
pub(crate) use document::code_lens;
pub(crate) use document::document_highlight;
pub(crate) use document::document_links;
pub(crate) use document::folding_ranges;
pub(crate) use document::inlay_hints;
pub(crate) use document::selection_ranges;
pub(crate) use document::semantic_tokens_full;
pub(crate) use document::semantic_tokens_range;
pub(crate) use edits::code_actions;
pub(crate) use edits::formatting;
pub(crate) use edits::linked_editing_range;
pub(crate) use edits::prepare_rename;
pub(crate) use edits::rename;
pub(crate) use edits::will_rename_files;
pub(crate) use hierarchy::incoming_calls;
pub(crate) use hierarchy::outgoing_calls;
pub(crate) use hierarchy::prepare_call_hierarchy;
pub(crate) use navigation::document_symbols;
pub(crate) use navigation::execute_command;
pub(crate) use navigation::find_references;
pub(crate) use navigation::goto_declaration;
pub(crate) use navigation::goto_definition;
pub(crate) use navigation::goto_type_definition;
pub(crate) use navigation::hover;
pub(crate) use navigation::workspace_symbols;

// Release the document manager lock before an analysis query or disk access.
fn lookup_file(snapshot: &ServerSnapshot, uri: &lsp_types::Uri) -> anyhow::Result<Option<FileId>> {
    let path = path_buf_from_url(uri)?;
    Ok(snapshot.document_manager.read().lookup_by_path_buf(&path))
}

fn file_id(snapshot: &ServerSnapshot, uri: &lsp_types::Uri) -> anyhow::Result<Option<FileId>> {
    if snapshot.virtual_path_for_uri(uri).is_some() {
        return Ok(None);
    }
    lookup_file(snapshot, uri)
}

fn file_with_lines<'a>(
    snapshot: &'a ServerSnapshot,
    uri: &lsp_types::Uri,
) -> anyhow::Result<Option<(FileId, &'a LineIndex)>> {
    let Some(id) = file_id(snapshot, uri)? else {
        return Ok(None);
    };
    Ok(snapshot
        .analysis_snapshot
        .line_index(id)?
        .map(|lines| (id, lines)))
}

fn file_position<'a>(
    snapshot: &'a ServerSnapshot,
    params: &lsp_types::TextDocumentPositionParams,
) -> anyhow::Result<Option<(FilePosition, &'a LineIndex)>> {
    position_at(snapshot, &params.text_document.uri, params.position)
}

fn position_at<'a>(
    snapshot: &'a ServerSnapshot,
    uri: &lsp_types::Uri,
    position: lsp_types::Position,
) -> anyhow::Result<Option<(FilePosition, &'a LineIndex)>> {
    let Some((file_id, lines)) = file_with_lines(snapshot, uri)? else {
        return Ok(None);
    };
    Ok(offset_from_lsp_position(lines, position).map(|pos| (FilePosition { file_id, pos }, lines)))
}

fn offset_from_lsp_position(
    line_index: &LineIndex,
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
    let Some(file_id) = file_id(snapshot, &params.text_document.uri)? else {
        return Ok(String::new());
    };
    let rendered_hir = snapshot.analysis_snapshot.show_hir(file_id)?;
    Ok(rendered_hir.unwrap_or_default())
}

pub(crate) fn show_syntax_tree(
    snapshot: &ServerSnapshot,
    params: ShowSyntaxTreeParams,
) -> anyhow::Result<String> {
    let Some(file_id) = file_id(snapshot, &params.text_document.uri)? else {
        return Ok(String::new());
    };
    let rendered_syntax_tree = snapshot.analysis_snapshot.show_syntax_tree(file_id)?;
    Ok(rendered_syntax_tree.unwrap_or_default())
}
