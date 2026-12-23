//! Opt-in read requests. No workspace walks, Bazel invocations or fetches here.
use std::path::MAIN_SEPARATOR;
use std::path::Path;

use lsp_types::TextDocumentPositionParams;
use pesto_bazel::Label;
use pesto_ide::FileLoader;
use pesto_ide::FilePosition;
use pesto_ide::WorkspaceTarget;
use pesto_syntax::ast;
use pesto_syntax::ast::AstToken;
use serde_json::Value;
use serde_json::json;

use crate::convert;
use crate::extensions::TargetParams;
use crate::server::ServerSnapshot;

fn position(
    snapshot: &ServerSnapshot,
    params: TextDocumentPositionParams,
) -> anyhow::Result<Option<FilePosition>> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    let Some(file_id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
        return Ok(None);
    };
    Ok(
        convert::text_size_from_lsp_position(snapshot, file_id, params.position)?
            .map(|pos| FilePosition { file_id, pos }),
    )
}

fn declaration(
    snapshot: &ServerSnapshot,
    location: Option<&pesto_ide::Location>,
) -> anyhow::Result<Option<lsp_types::Location>> {
    let Some(loc) = location else {
        return Ok(None);
    };
    let Some(index) = snapshot.analysis_snapshot.line_index(loc.file_id)? else {
        return Ok(None);
    };
    let Some(uri) = snapshot.document_manager.read().uri(loc.file_id) else {
        return Ok(None);
    };
    Ok(convert::lsp_range_from_text_range(loc.range, index)
        .map(|range| lsp_types::Location { uri, range }))
}

fn target_info(snapshot: &ServerSnapshot, t: WorkspaceTarget) -> anyhow::Result<Value> {
    let root = if t.repository.starts_with("file:") {
        t.repository.parse::<lsp_types::Uri>().ok()
    } else {
        convert::url_from_path_buf(&snapshot.root)
    };
    let prefix = if t.repository.is_empty() || t.repository.starts_with("file:") {
        String::new()
    } else {
        format!("@@{}", t.repository)
    };
    let mut result = json!({"name":t.name,"repository":t.repository,"package":t.package,"rootUri":root,
        "label":format!("{prefix}//{}:{}",t.package,t.name),"confirmed":t.confirmed});
    if let Some(loc) = declaration(snapshot, t.declaration.as_ref())? {
        result["location"] = json!(loc);
    }
    if let Some(rule) = t.rule_kind {
        result["ruleKind"] = json!(rule);
    }
    Ok(result)
}

pub(crate) fn targets(snapshot: &ServerSnapshot, params: TargetParams) -> anyhow::Result<Value> {
    let page = snapshot.analysis_snapshot.target_page(
        &params.repository,
        params.package.as_deref(),
        &params.search,
        params.offset,
        params.limit.unwrap_or(100).clamp(1, 500),
    )?;
    let targets = page
        .targets
        .into_iter()
        .map(|t| target_info(snapshot, t))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let partial =
        snapshot.workspace_index_pending || snapshot.analysis_snapshot.target_index_incomplete()?;
    Ok(
        json!({"targets":targets,"packages":page.packages,"total":page.total,"revision":snapshot.revision,"partial":partial}),
    )
}

pub(crate) fn target_at_cursor(
    snapshot: &ServerSnapshot,
    params: TextDocumentPositionParams,
) -> anyhow::Result<Option<Value>> {
    let Some(pos) = position(snapshot, params)? else {
        return Ok(None);
    };
    snapshot
        .analysis_snapshot
        .target_at_cursor(pos)?
        .map(|target| target_info(snapshot, target))
        .transpose()
}

pub(crate) fn inferred_type(
    snapshot: &ServerSnapshot,
    params: TextDocumentPositionParams,
) -> anyhow::Result<Option<String>> {
    let Some(pos) = position(snapshot, params)? else {
        return Ok(None);
    };
    Ok(snapshot.analysis_snapshot.inferred_type(pos)?)
}

pub(crate) fn explain_type(
    snapshot: &ServerSnapshot,
    params: TextDocumentPositionParams,
) -> anyhow::Result<Option<Value>> {
    let Some(pos) = position(snapshot, params)? else {
        return Ok(None);
    };
    let Some(info) = snapshot.analysis_snapshot.explain_type(pos)? else {
        return Ok(None);
    };
    let mut result = json!({"inferredType": info.inferred_type, "evidence": info.evidence});
    if let Some(location) = declaration(snapshot, info.declaration.as_ref())? {
        result["declaration"] = json!(location);
    }
    if let Some(reason) = info.unknown_reason {
        result["unknownReason"] = json!(reason);
    }
    Ok(Some(result))
}

fn literal(text: &str, pos: FilePosition) -> Option<Box<str>> {
    let syntax = pesto_syntax::parse_module(text, &mut |_| {}).syntax();
    let mut tokens = syntax.token_at_offset(pos.pos);
    tokens.find_map(ast::String::cast)?.value()
}

fn safe_component_path(s: &str) -> bool {
    s.is_empty()
        || (!s.contains(['\\', ':', '\0'])
            && Path::new(s)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))))
}

pub(crate) fn resolve_label(
    snapshot: &ServerSnapshot,
    params: TextDocumentPositionParams,
) -> anyhow::Result<Value> {
    let Some(pos) = position(snapshot, params)? else {
        return Ok(json!({"message":"Open a Starlark file to inspect a label."}));
    };
    let Some(text) = snapshot
        .analysis_snapshot
        .file_contents(pos.file_id)?
        .and_then(|text| literal(text, pos))
    else {
        return Ok(json!({"message":"Place the cursor on a literal Bazel label."}));
    };
    let mut result = json!({"label":text});
    let Ok(label) = Label::parse(&text) else {
        result["message"] = json!(format!("Invalid Bazel label {text}."));
        return Ok(result);
    };
    if label.repo().contains('/')
        || ![label.repo(), label.package(), label.target()]
            .into_iter()
            .all(safe_component_path)
    {
        result["message"] = json!(format!("Invalid path in label {text}."));
        return Ok(result);
    }
    let resolved = match snapshot.loader.resolve_label(&label, pos.file_id) {
        Ok(Some(resolved)) => resolved,
        Ok(None) => {
            result["message"] = json!(format!(
                "Repository mapping for {text} is unavailable or still loading."
            ));
            return Ok(result);
        }
        Err(err) => {
            result["message"] = json!(format!("{text} could not be resolved. {err}"));
            return Ok(result);
        }
    };
    let root = &resolved.root;
    if !root.is_dir() {
        result["message"] = json!(format!(
            "The repository for {text} is unavailable locally. Expected {}.",
            root.display()
        ));
        return Ok(result);
    }
    let uri = convert::url_from_path_buf(root);
    result["repositoryUri"] = json!(uri);
    let package = resolved
        .resolved_path
        .strip_prefix(root)?
        .to_string_lossy()
        .replace(MAIN_SEPARATOR, "/");
    let repo = if label.kind() == pesto_bazel::label::RepoKind::Current {
        snapshot.loader.repository_id(pos.file_id)
    } else if root == &snapshot.root {
        String::new()
    } else if root.starts_with(&snapshot.root) {
        uri.map_or_default(|u| u.as_str().to_string())
    } else {
        root.file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned())
    };
    let path = resolved.resolved_path.join(label.target());
    let message = if let Some(target) =
        snapshot
            .analysis_snapshot
            .workspace_target(&repo, &package, label.target())?
    {
        if let Some(location) = declaration(snapshot, target.declaration.as_ref())? {
            result["location"] = json!(location);
            format!("{text} resolves to a declaration in //{package}.")
        } else {
            format!(
                "Bazel confirmed {text}. No literal declaration was found, possibly because a macro generated it."
            )
        }
    } else if path.is_file() {
        result["location"] =
            json!({"uri":convert::url_from_path_buf(&path),"range":lsp_types::Range::default()});
        format!("{text} resolves to {}.", path.display())
    } else if !resolved.resolved_path.join("BUILD.bazel").is_file()
        && !resolved.resolved_path.join("BUILD").is_file()
    {
        format!("No BUILD file for //{package} in {}.", root.display())
    } else if snapshot.workspace_index_pending
        || snapshot.analysis_snapshot.target_index_incomplete()?
    {
        format!("No declaration for {text} in the current partial index.")
    } else {
        format!(
            "No declaration or source file for {text}. Check the target name or whether it is generated by a macro."
        )
    };
    result["message"] = json!(message);
    Ok(result)
}
