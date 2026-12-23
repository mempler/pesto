use std::ops::Range;

use anyhow::format_err;
use line_index::LineIndex;
use line_index::WideEncoding;
use line_index::WideLineCol;
use pesto_common::FileId;
use pesto_ide::LocationLink;

use crate::convert;
use crate::server::ServerSnapshot;

pub(crate) fn text_offset(
    line_index: &LineIndex,
    pos: lsp_types::Position,
) -> anyhow::Result<usize> {
    let line_col = line_index
        .to_utf8(
            WideEncoding::Utf16,
            WideLineCol {
                line: pos.line,
                col: pos.character,
            },
        )
        .ok_or_else(|| format_err!("error converting wide line col to utf-8"))?;
    line_index
        .offset(line_col)
        .map(Into::into)
        .ok_or_else(|| format_err!("invalid offset"))
}

pub(crate) fn text_range(
    line_index: &LineIndex,
    range: lsp_types::Range,
) -> anyhow::Result<Range<usize>> {
    let start = text_offset(line_index, range.start)?;
    let end = text_offset(line_index, range.end)?;
    Ok(start..end)
}

pub(crate) fn apply_document_content_changes(
    mut current_document_contents: String,
    content_changes: Vec<lsp_types::TextDocumentContentChangeEvent>,
) -> anyhow::Result<String> {
    let mut line_index = LineIndex::new(&current_document_contents);
    for change in content_changes {
        let Some(pos_range) = change.range else {
            current_document_contents = change.text;
            line_index = LineIndex::new(&current_document_contents);
            continue;
        };
        let range = text_range(&line_index, pos_range)?;
        if current_document_contents.get(range.clone()).is_none() {
            return Err(format_err!("invalid document change range"));
        }
        current_document_contents.replace_range(range, &change.text);
        line_index = LineIndex::new(&current_document_contents);
    }

    Ok(current_document_contents)
}

pub(crate) fn response_from_locations<T, U>(
    snapshot: &ServerSnapshot,
    source_file_id: FileId,
    locations: T,
) -> U
where
    T: Iterator<Item = LocationLink>,
    U: From<Vec<lsp_types::Location>> + From<Vec<lsp_types::LocationLink>>,
{
    let Ok(Some(source_line_index)) = snapshot.analysis_snapshot.line_index(source_file_id) else {
        return Vec::<lsp_types::Location>::new().into();
    };
    response_from_locations_with_line_index(snapshot, source_line_index, locations)
}

pub(crate) fn response_from_locations_with_line_index<T, U>(
    snapshot: &ServerSnapshot,
    source_line_index: &LineIndex,
    locations: T,
) -> U
where
    T: Iterator<Item = LocationLink>,
    U: From<Vec<lsp_types::Location>> + From<Vec<lsp_types::LocationLink>>,
{
    let resolve_virtual_target = |virtual_path: &str| -> Option<(lsp_types::Uri, String)> {
        let content = snapshot
            .analysis_snapshot
            .virtual_document(virtual_path)
            .ok()??;
        let uri = if snapshot.config.supports_virtual_builtins {
            convert::virtual_url_from_path(virtual_path)?
        } else {
            let path = snapshot.materialize_virtual_builtin(virtual_path, &content)?;
            convert::url_from_path_buf(path)?
        };
        Some((uri, content))
    };

    let to_lsp_location = |location: LocationLink| -> Option<lsp_types::Location> {
        let location = match location {
            LocationLink::Local {
                target_range,
                target_file_id,
                ..
            } => {
                let target_line_index = snapshot
                    .analysis_snapshot
                    .line_index(target_file_id)
                    .ok()??;
                let range = convert::lsp_range_from_text_range(target_range, target_line_index);
                lsp_types::Location {
                    uri: convert::url_from_path_buf(
                        snapshot
                            .document_manager
                            .read()
                            .lookup_by_file_id(target_file_id),
                    )?,
                    range: range?,
                }
            }
            LocationLink::External { target_path, .. } => lsp_types::Location {
                uri: convert::url_from_path_buf(target_path)?,
                range: Default::default(),
            },
            LocationLink::Virtual {
                target_selection_range,
                virtual_path,
                ..
            } => {
                let (uri, content) = resolve_virtual_target(&virtual_path)?;
                let target_line_index = LineIndex::new(&content);
                let range =
                    convert::lsp_range_from_text_range(target_selection_range, &target_line_index)?;
                lsp_types::Location { uri, range }
            }
        };

        Some(location)
    };

    let to_lsp_location_link = |location: LocationLink| -> Option<lsp_types::LocationLink> {
        let location_link = match location {
            LocationLink::Local {
                origin_selection_range,
                target_range,
                target_file_id,
                ..
            } => {
                let target_line_index = snapshot
                    .analysis_snapshot
                    .line_index(target_file_id)
                    .ok()??;
                let range = convert::lsp_range_from_text_range(target_range, target_line_index);
                lsp_types::LocationLink {
                    origin_selection_range: origin_selection_range.and_then(|range| {
                        convert::lsp_range_from_text_range(range, source_line_index)
                    }),
                    target_range: range?,
                    target_selection_range: range?,
                    target_uri: convert::url_from_path_buf(
                        snapshot
                            .document_manager
                            .read()
                            .lookup_by_file_id(target_file_id),
                    )?,
                }
            }
            LocationLink::External {
                origin_selection_range,
                target_path,
            } => lsp_types::LocationLink {
                origin_selection_range: origin_selection_range
                    .and_then(|range| convert::lsp_range_from_text_range(range, source_line_index)),
                target_range: Default::default(),
                target_selection_range: Default::default(),
                target_uri: convert::url_from_path_buf(target_path)?,
            },
            LocationLink::Virtual {
                origin_selection_range,
                target_range,
                target_selection_range,
                virtual_path,
            } => {
                let (target_uri, content) = resolve_virtual_target(&virtual_path)?;
                let target_line_index = LineIndex::new(&content);
                let target_range =
                    convert::lsp_range_from_text_range(target_range, &target_line_index)?;
                let target_selection_range =
                    convert::lsp_range_from_text_range(target_selection_range, &target_line_index)?;
                lsp_types::LocationLink {
                    origin_selection_range: origin_selection_range.and_then(|range| {
                        convert::lsp_range_from_text_range(range, source_line_index)
                    }),
                    target_range,
                    target_selection_range,
                    target_uri,
                }
            }
        };

        Some(location_link)
    };

    if snapshot.config.has_text_document_definition_link_support() {
        locations
            .filter_map(to_lsp_location_link)
            .collect::<Vec<_>>()
            .into()
    } else {
        locations
            .filter_map(to_lsp_location)
            .collect::<Vec<_>>()
            .into()
    }
}
