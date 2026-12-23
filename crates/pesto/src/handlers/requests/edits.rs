//! Changes to files, including rename validation and editor-version checks.

use anyhow::anyhow;
use pesto_ide::CodeActionKind;

use super::file_id;
use super::file_position;
use crate::buildifier::BuildifierInput;
use crate::convert;
use crate::convert::path_buf_from_url;
use crate::server::ServerSnapshot;

pub(crate) fn prepare_rename(
    snapshot: &ServerSnapshot,
    params: lsp_types::TextDocumentPositionParams,
) -> anyhow::Result<Option<lsp_types::PrepareRenameResponse>> {
    let Some((position, line_index)) = file_position(snapshot, &params)? else {
        return Ok(None);
    };
    let Some((range, placeholder)) = snapshot.analysis_snapshot.prepare_rename(position)? else {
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
    let Some((position, _)) = file_position(snapshot, &params.text_document_position)? else {
        return Ok(None);
    };
    if snapshot.workspace_index_pending && snapshot.analysis_snapshot.is_target_rename(position)? {
        return Err(anyhow!(
            "Cannot rename a target while the workspace index is incomplete. Enable workspace indexing and wait for it to finish."
        ));
    }
    let edits = match snapshot
        .analysis_snapshot
        .rename(position, &params.new_name)?
    {
        Ok(Some(edits)) => edits,
        Ok(None) => return Ok(None),
        Err(msg) => return Err(anyhow!("{msg}")),
    };
    // Closed files have no editor version to guard the edit. A filesystem
    // notification may still be in flight, so verify their indexed text.
    for (id, _) in &edits {
        if !snapshot.open_versions.contains_key(id) {
            let path = snapshot.document_manager.read().lookup_by_file_id(*id);
            let current = std::fs::read_to_string(&path)?;
            if snapshot.analysis_snapshot.file_contents(*id)? != Some(current.as_str()) {
                return Err(anyhow!(
                    "{} changed on disk. Refresh before renaming.",
                    path.display()
                ));
            }
        }
    }
    Ok(Some(convert::lsp_workspace_edit_from_native(
        snapshot, edits,
    )?))
}

pub(crate) fn linked_editing_range(
    snapshot: &ServerSnapshot,
    params: lsp_types::LinkedEditingRangeParams,
) -> anyhow::Result<Option<lsp_types::LinkedEditingRanges>> {
    let Some((position, line_index)) =
        file_position(snapshot, &params.text_document_position_params)?
    else {
        return Ok(None);
    };
    let Some(ranges) = snapshot.analysis_snapshot.linked_editing_ranges(position)? else {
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

pub(crate) fn code_actions(
    snapshot: &ServerSnapshot,
    params: lsp_types::CodeActionParams,
) -> anyhow::Result<Option<lsp_types::CodeActionResponse>> {
    let Some(file_id) = file_id(snapshot, &params.text_document.uri)? else {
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

pub(crate) fn formatting(
    input: Option<BuildifierInput>,
    cancelled: impl Fn() -> bool,
) -> anyhow::Result<Option<Vec<lsp_types::TextEdit>>> {
    let Some(input) = input else {
        return Ok(None);
    };
    let output = match input.run(&[], cancelled) {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let contents = input.contents;
    if !output.status.success() {
        return Ok(None);
    }
    let formatted = String::from_utf8(output.stdout)?;
    if formatted == contents {
        return Ok(Some(Vec::new()));
    }
    let end_offset = pesto_syntax::TextSize::from(contents.len() as u32);
    let line_index = line_index::LineIndex::new(&contents);
    let Some(end) = convert::lsp_position_from_text_size(end_offset, &line_index) else {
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
