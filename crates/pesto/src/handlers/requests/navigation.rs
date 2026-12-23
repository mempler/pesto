//! Definitions, hover and symbols work on both indexed files and generated
//! builtin documents. References and workspace searches use indexed files.

use line_index::LineIndex;
use pesto_common::FileId;
use pesto_ide::FilePosition;

use super::file_position;
use super::lookup_file;
use super::offset_from_lsp_position;
use crate::convert;
use crate::convert::path_buf_from_url;
use crate::server::ServerSnapshot;
use crate::utils::response_from_locations;
use crate::utils::response_from_locations_with_line_index;

enum Source<'a> {
    File(FileId, &'a LineIndex),
    Virtual(String, LineIndex),
}

impl<'a> Source<'a> {
    fn resolve(snapshot: &'a ServerSnapshot, uri: &lsp_types::Uri) -> anyhow::Result<Option<Self>> {
        if let Some(path) = snapshot.virtual_path_for_uri(uri) {
            let Some(contents) = snapshot.analysis_snapshot.virtual_document(&path)? else {
                return Ok(None);
            };
            return Ok(Some(Self::Virtual(path, LineIndex::new(&contents))));
        }
        let Some(id) = lookup_file(snapshot, uri)? else {
            return Ok(None);
        };
        Ok(snapshot
            .analysis_snapshot
            .line_index(id)?
            .map(|lines| Self::File(id, lines)))
    }

    fn lines(&self) -> &LineIndex {
        match self {
            Self::File(_, lines) => lines,
            Self::Virtual(_, lines) => lines,
        }
    }
}

enum Destination {
    Definition { skip_re_exports: bool },
    Type,
}

pub(crate) fn goto_definition(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    let skip_re_exports = snapshot.config.goto_definition_skip_re_exports;
    goto(
        snapshot,
        params,
        Destination::Definition { skip_re_exports },
    )
}

pub(crate) fn goto_declaration(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    goto(
        snapshot,
        params,
        Destination::Definition {
            skip_re_exports: true,
        },
    )
}

pub(crate) fn goto_type_definition(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    goto(snapshot, params, Destination::Type)
}

fn goto(
    snapshot: &ServerSnapshot,
    params: lsp_types::GotoDefinitionParams,
    destination: Destination,
) -> anyhow::Result<Option<lsp_types::GotoDefinitionResponse>> {
    let params = params.text_document_position_params;
    let Some(source) = Source::resolve(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    let Some(pos) = offset_from_lsp_position(source.lines(), params.position) else {
        return Ok(None);
    };
    let analysis = &snapshot.analysis_snapshot;
    let response = match source {
        Source::Virtual(path, lines) => {
            let locations = analysis
                .virtual_goto_definition(&path, pos)?
                .unwrap_or_default();
            response_from_locations_with_line_index(snapshot, &lines, locations.into_iter())
        }
        Source::File(file_id, _) => {
            let position = FilePosition { file_id, pos };
            let locations = match destination {
                Destination::Definition { skip_re_exports } => {
                    analysis.goto_definition(position, skip_re_exports)?
                }
                Destination::Type => analysis.goto_type_definition(position)?,
            }
            .unwrap_or_default();
            response_from_locations(snapshot, file_id, locations.into_iter())
        }
    };
    Ok(Some(response))
}

pub(crate) fn hover(
    snapshot: &ServerSnapshot,
    params: lsp_types::HoverParams,
) -> anyhow::Result<Option<lsp_types::Hover>> {
    let params = params.text_document_position_params;
    let Some(source) = Source::resolve(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    let Some(pos) = offset_from_lsp_position(source.lines(), params.position) else {
        return Ok(None);
    };
    let analysis = &snapshot.analysis_snapshot;
    let hover = match &source {
        Source::Virtual(path, _) => analysis.virtual_hover(path, pos)?,
        Source::File(file_id, _) => analysis.hover(FilePosition {
            file_id: *file_id,
            pos,
        })?,
    };
    Ok(hover.map(|hover| lsp_types::Hover {
        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: hover.contents.value,
        }),
        range: hover
            .range
            .and_then(|r| convert::lsp_range_from_text_range(r, source.lines())),
    }))
}

pub(crate) fn document_symbols(
    snapshot: &ServerSnapshot,
    params: lsp_types::DocumentSymbolParams,
) -> anyhow::Result<Option<lsp_types::DocumentSymbolResponse>> {
    let Some(source) = Source::resolve(snapshot, &params.text_document.uri)? else {
        return Ok(None);
    };
    let analysis = &snapshot.analysis_snapshot;
    let symbols = match &source {
        Source::Virtual(path, _) => analysis.virtual_document_symbols(path)?,
        Source::File(id, _) => analysis.document_symbols(*id)?,
    };
    Ok(symbols.map(|symbols| {
        symbols
            .into_iter()
            .filter_map(|symbol| convert::lsp_document_symbol_from_native(symbol, source.lines()))
            .collect::<Vec<_>>()
            .into()
    }))
}

pub(crate) fn find_references(
    snapshot: &ServerSnapshot,
    params: lsp_types::ReferenceParams,
) -> anyhow::Result<Option<Vec<lsp_types::Location>>> {
    let Some((position, _)) = file_position(snapshot, &params.text_document_position)? else {
        return Ok(None);
    };
    let locations = snapshot
        .analysis_snapshot
        .find_references(position, params.context.include_declaration)?
        .unwrap_or_default();
    Ok(Some(lsp_locations(snapshot, locations)?))
}

fn lsp_location(
    snapshot: &ServerSnapshot,
    location: pesto_ide::Location,
) -> anyhow::Result<Option<lsp_types::Location>> {
    let Some(lines) = snapshot.analysis_snapshot.line_index(location.file_id)? else {
        return Ok(None);
    };
    let Some(range) = convert::lsp_range_from_text_range(location.range, lines) else {
        return Ok(None);
    };
    Ok(snapshot
        .document_manager
        .read()
        .uri(location.file_id)
        .map(|uri| lsp_types::Location { uri, range }))
}

fn lsp_locations(
    snapshot: &ServerSnapshot,
    locations: Vec<pesto_ide::Location>,
) -> anyhow::Result<Vec<lsp_types::Location>> {
    let mut resp = Vec::with_capacity(locations.len());
    for location in locations {
        if let Some(location) = lsp_location(snapshot, location)? {
            resp.push(location);
        }
    }
    Ok(resp)
}

pub(crate) fn workspace_symbols(
    snapshot: &ServerSnapshot,
    params: lsp_types::WorkspaceSymbolParams,
) -> anyhow::Result<Option<lsp_types::WorkspaceSymbolResponse>> {
    let symbols = snapshot.analysis_snapshot.workspace_symbols(params.query)?;
    let mut lsp_symbols = Vec::with_capacity(symbols.len());
    for sym in symbols {
        let Some(location) = lsp_location(snapshot, sym.location)? else {
            continue;
        };
        lsp_symbols.push(lsp_types::WorkspaceSymbol {
            name: sym.name,
            kind: convert::lsp_symbol_kind_from_native(sym.kind),
            tags: None,
            container_name: sym.container_name,
            location: lsp_types::OneOf::Left(location),
            data: None,
        });
    }
    Ok(Some(lsp_types::WorkspaceSymbolResponse::Nested(
        lsp_symbols,
    )))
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
            let locations = find_bazel_rules_for_file(snapshot, &path)?;
            Ok(Some(serde_json::to_value(locations)?))
        }
        _ => Ok(None),
    }
}

fn find_bazel_rules_for_file(
    snapshot: &ServerSnapshot,
    target_path: &std::path::Path,
) -> anyhow::Result<Vec<lsp_types::Location>> {
    if !target_path.starts_with(&snapshot.root) {
        return Ok(Vec::new());
    }
    let root = crate::workspace::root_for(target_path, &snapshot.root);
    // A BUILD created in the editor can introduce a package boundary before
    // it reaches disk. Never search above the source's own repository.
    let open = snapshot.document_manager.read().open_build_files();
    let owner = target_path
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(&root))
        .find_map(|dir| {
            open.iter()
                .find(|p| p.parent() == Some(dir))
                .cloned()
                .or_else(|| crate::document::find_build_file(dir).map(|name| dir.join(name)))
                .map(|build| (dir, build))
        });
    let Some((dir, build)) = owner else {
        return Ok(Vec::new());
    };
    let package = dir
        .strip_prefix(&root)?
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    let name = target_path
        .strip_prefix(dir)?
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    let repository = snapshot.loader.repository_for_path(&build, Some(&root));
    let matches = snapshot
        .analysis_snapshot
        .rules_for_file(&repository, &package, &name)?;
    let mut locations = lsp_locations(snapshot, matches)?;
    let indexed = {
        let documents = snapshot.document_manager.read();
        documents
            .lookup_by_path_buf(&build)
            .is_some_and(|id| documents.get(id).is_some())
    };
    if !indexed
        && let Ok(text) = std::fs::read_to_string(&build)
        && let Some(uri) = convert::url_from_path_buf(&build)
    {
        let lines = LineIndex::new(&text);
        for span in pesto_ide::AnalysisSnapshot::unindexed_file_rule_ranges(&text, &package, &name)
        {
            if let Some(range) = convert::lsp_range_from_text_range(span, &lines) {
                locations.push(lsp_types::Location {
                    uri: uri.clone(),
                    range,
                });
            }
        }
    }
    Ok(locations)
}
