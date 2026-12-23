//! Call hierarchy ranges belong to the caller in both directions.

use pesto_ide::CallHierarchyItem;

use super::file_position;
use super::position_at;
use crate::convert;
use crate::server::ServerSnapshot;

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
    let Some(uri) = snapshot.document_manager.read().uri(item.file_id) else {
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
    let Some((position, _)) = file_position(snapshot, &params.text_document_position_params)?
    else {
        return Ok(None);
    };
    let Some(items) = snapshot
        .analysis_snapshot
        .prepare_call_hierarchy(position)?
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
    let Some((position, _)) = position_at(
        snapshot,
        &params.item.uri,
        params.item.selection_range.start,
    )?
    else {
        return Ok(None);
    };
    let Some(calls) = snapshot.analysis_snapshot.incoming_calls(position)? else {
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
    let Some((position, line_index)) = position_at(
        snapshot,
        &params.item.uri,
        params.item.selection_range.start,
    )?
    else {
        return Ok(None);
    };
    let Some(calls) = snapshot.analysis_snapshot.outgoing_calls(position)? else {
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
