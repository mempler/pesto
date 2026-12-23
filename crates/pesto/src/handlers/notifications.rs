use crate::convert;
use crate::server::Server;
use crate::server::extract_module_names_from_text;
use crate::utils::apply_document_content_changes;

fn is_module_bazel_path(path: &std::path::Path) -> bool {
    matches!(
        path.file_name().and_then(|f| f.to_str()),
        Some(name) if name == "MODULE.bazel" || name.ends_with(".MODULE.bazel")
    )
}

fn is_virtual_builtin_uri(server: &Server, uri: &lsp_types::Uri) -> bool {
    if convert::virtual_path_from_url(uri).is_some() {
        return true;
    }
    convert::path_buf_from_url(uri)
        .is_ok_and(|path| path.starts_with(server.virtual_builtin_cache_dir.as_ref()))
}

pub(crate) fn did_open_text_document(
    server: &mut Server,
    params: lsp_types::DidOpenTextDocumentParams,
) -> anyhow::Result<()> {
    if is_virtual_builtin_uri(server, &params.text_document.uri) {
        return Ok(());
    }
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if is_module_bazel_path(&path) {
        let names = extract_module_names_from_text(&params.text_document.text);
        server.registry.request(names, false);
    }
    server
        .document_manager
        .write()
        .open_editor(path, params.text_document);
    Ok(())
}

pub(crate) fn did_close_text_document(
    server: &mut Server,
    params: lsp_types::DidCloseTextDocumentParams,
) -> anyhow::Result<()> {
    if is_virtual_builtin_uri(server, &params.text_document.uri) {
        return Ok(());
    }
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    let mut documents = server.document_manager.write();
    let draft = documents
        .lookup_by_path_buf(&path)
        .filter(|id| documents.has_draft(*id))
        .map(|id| documents.lookup_by_file_id(id));
    documents.close(&path);
    drop(documents);
    if let Some(path) = draft {
        server.refresh_package(&path);
    }
    server.send_notification::<lsp_types::notification::PublishDiagnostics>(
        lsp_types::PublishDiagnosticsParams {
            uri: params.text_document.uri,
            diagnostics: Vec::new(),
            version: None,
        },
    );
    Ok(())
}

pub(crate) fn did_change_text_document(
    server: &mut Server,
    params: lsp_types::DidChangeTextDocumentParams,
) -> anyhow::Result<()> {
    if is_virtual_builtin_uri(server, &params.text_document.uri) {
        return Ok(());
    }
    let mut document_manager = server.document_manager.write();
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if let Some(file_id) = document_manager.lookup_by_path_buf(&path)
        && let Some(stamp) = document_manager.stamp(file_id)
        && stamp.version < params.text_document.version
        && let Some(document) = document_manager.get(file_id)
    {
        let contents =
            apply_document_content_changes(document.contents.clone(), params.content_changes)?;
        document_manager.modify(file_id, contents, params.text_document.version);
    }
    Ok(())
}

pub(crate) fn did_save_text_document(
    server: &mut Server,
    params: lsp_types::DidSaveTextDocumentParams,
) -> anyhow::Result<()> {
    if is_virtual_builtin_uri(server, &params.text_document.uri) {
        return Ok(());
    }
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if crate::stubs::matches_stub(&server.config.args.stub_paths, &path) {
        server.refresh_stubs();
    }
    let saved = server.document_manager.write().saved(&path);
    if let Some(saved) = saved {
        configuration_saved(server, &saved);
    }
    Ok(())
}

// The editor may report one write both as a save and as a filesystem event.
fn configuration_saved(server: &mut Server, path: &std::path::PathBuf) {
    match path.file_name().and_then(|name| name.to_str()) {
        Some(name) if pesto_bazel::is_build_file_name(name) => {
            server.refresh_package(path);
            return;
        }
        Some(name) if name == ".bazelversion" || pesto_bazel::is_bazeliskrc_file_name(name) => {
            if server.bazel_ready {
                server.refresh_flag_catalog();
            } else {
                server.retry_bazel_init();
            }
            return;
        }
        Some(
            "MODULE.bazel" | "MODULE.bazel.lock" | "REPO.bazel" | "VENDOR.bazel" | "WORKSPACE"
            | "WORKSPACE.bazel" | "WORKSPACE.bzlmod" | ".bazelrc",
        ) => {}
        _ if is_module_bazel_path(path) => {}
        _ => return,
    }
    server.reset_targets();
    server.bazel_client.clear_repo_mappings();
    server.loader.clear_repo_map_cache();
    server.analysis.invalidate_type_inference();
    server.fetched_repos.clear();
    server.pending_repos.clear();
    server.pending_files.clear();
    let open_ids = server.document_manager.read().open_file_ids();
    server.force_analysis_for_files.extend(open_ids);
    if server.bazel_ready {
        server.spawn_repo_mapping_prefetch();
        server.refresh_all_workspace_targets();
    } else {
        server.retry_bazel_init();
    }
    let dm = server.document_manager.read();
    let file_id = dm.lookup_by_path_buf(path);
    let names = file_id
        .filter(|_| is_module_bazel_path(path))
        .and_then(|id| dm.get(id))
        .map_or_default(|doc| extract_module_names_from_text(&doc.contents));
    drop(dm);
    server.registry.request(names, true);
}

#[expect(clippy::unnecessary_wraps)]
pub(crate) fn did_change_watched_files(
    server: &mut Server,
    params: lsp_types::DidChangeWatchedFilesParams,
) -> anyhow::Result<()> {
    let mut refresh_stubs = false;
    for event in params.changes {
        let Ok(path) = convert::path_buf_from_url(&event.uri) else {
            continue;
        };
        // Explicit stub inputs can live outside the indexed workspace.
        if crate::stubs::matches_stub(&server.config.args.stub_paths, &path) {
            refresh_stubs = true;
            if path
                .extension()
                .is_some_and(|ext| ext == "pyi" || ext == "star")
            {
                continue;
            }
        }
        if path.file_name().is_some_and(|name| name == ".bazelignore") {
            server.rescan_workspace();
            server.reset_targets();
            server.refresh_all_workspace_targets();
            continue;
        }
        if server
            .document_manager
            .read()
            .ignored
            .ignored_event(&server.workspace.root, &path)
        {
            continue;
        }
        match event.typ {
            lsp_types::FileChangeType::CREATED | lsp_types::FileChangeType::CHANGED => {
                if let Ok(contents) = std::fs::read_to_string(&path) {
                    server
                        .document_manager
                        .write()
                        .load_disk_file(path.clone(), contents);
                }
            }
            lsp_types::FileChangeType::DELETED => {
                server.document_manager.write().remove_disk_file(&path);
            }
            _ => continue,
        }

        configuration_saved(server, &path);
    }
    if refresh_stubs {
        server.refresh_stubs();
    }
    Ok(())
}
