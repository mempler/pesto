use crate::convert;
use crate::server::extract_module_names_from_text;
use crate::server::Server;
use crate::utils::apply_document_content_changes;

fn is_module_bazel_path(path: &std::path::Path) -> bool {
    match path.file_name().and_then(|f| f.to_str()) {
        Some("MODULE.bazel") => true,
        Some(name) if name.ends_with(".MODULE.bazel") => true,
        _ => false,
    }
}

pub(crate) fn did_open_text_document(
    server: &mut Server,
    params: lsp_types::DidOpenTextDocumentParams,
) -> anyhow::Result<()> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    let is_module = is_module_bazel_path(&path);
    let text = params.text_document.text.clone();
    server.document_manager.write().open(
        path.clone(),
        params.text_document.version,
        params.text_document.text,
    );
    if is_module {
        let file_id = server.document_manager.read().lookup_by_path_buf(&path);
        let names = extract_module_names_from_text(&text);
        server.prefetch_bcr_metadata(names, file_id.into_iter().collect(), false);
    }
    Ok(())
}

pub(crate) fn did_close_text_document(
    server: &mut Server,
    params: lsp_types::DidCloseTextDocumentParams,
) -> anyhow::Result<()> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    server.document_manager.write().close(&path);
    Ok(())
}

pub(crate) fn did_change_text_document(
    server: &mut Server,
    params: lsp_types::DidChangeTextDocumentParams,
) -> anyhow::Result<()> {
    let mut document_manager = server.document_manager.write();
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if let Some(file_id) = document_manager.lookup_by_path_buf(&path) {
        let contents = document_manager
            .get(file_id)
            .map(|document| document.contents.clone())
            .expect("lookup contents of non-existent file");
        let contents = apply_document_content_changes(contents, params.content_changes);
        document_manager.modify(file_id, contents, Some(params.text_document.version))
    }
    Ok(())
}

pub(crate) fn did_save_text_document(
    server: &mut Server,
    params: lsp_types::DidSaveTextDocumentParams,
) -> anyhow::Result<()> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if server
        .document_manager
        .read()
        .lookup_by_path_buf(&path)
        .is_some()
    {
        match path.file_name().and_then(|file_name| file_name.to_str()) {
            Some(
                "MODULE.bazel" | "REPO.bazel" | "VENDOR.bazel" | "WORKSPACE" | "WORKSPACE.bazel"
                | "WORKSPACE.bzlmod",
            ) => {}
            Some(file_name) if file_name.ends_with(".MODULE.bazel") => {}
            Some(file_name) if starpls_bazel::is_build_file_name(file_name) => {
                server.refresh_all_workspace_targets();
                return Ok(());
            }
            _ => return Ok(()),
        }
        server.bazel_client.clear_repo_mappings();
        server.loader.clear_repo_map_cache();
        server.fetched_repos.clear();
        if server.has_bazel_init_err {
            server.retry_bazel_init();
        }
        if is_module_bazel_path(&path) {
            let dm = server.document_manager.read();
            if let Some(file_id) = dm.lookup_by_path_buf(&path) {
                let names = dm
                    .get(file_id)
                    .map(|doc| extract_module_names_from_text(&doc.contents))
                    .unwrap_or_default();
                drop(dm);
                server.prefetch_bcr_metadata(names, vec![file_id], true);
            }
        }
    }
    Ok(())
}

pub(crate) fn did_change_watched_files(
    server: &mut Server,
    params: lsp_types::DidChangeWatchedFilesParams,
) -> anyhow::Result<()> {
    for event in params.changes {
        let Ok(path) = convert::path_buf_from_url(&event.uri) else {
            continue;
        };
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

        match path.file_name().and_then(|file_name| file_name.to_str()) {
            Some(
                "MODULE.bazel" | "REPO.bazel" | "VENDOR.bazel" | "WORKSPACE" | "WORKSPACE.bazel"
                | "WORKSPACE.bzlmod",
            ) => {
                server.bazel_client.clear_repo_mappings();
                server.loader.clear_repo_map_cache();
                server.fetched_repos.clear();
                if server.has_bazel_init_err {
                    server.retry_bazel_init();
                }
                if is_module_bazel_path(&path) {
                    let dm = server.document_manager.read();
                    let file_id = dm.lookup_by_path_buf(&path);
                    let names = file_id
                        .and_then(|id| dm.get(id))
                        .map(|doc| extract_module_names_from_text(&doc.contents))
                        .unwrap_or_default();
                    drop(dm);
                    server.prefetch_bcr_metadata(names, file_id.into_iter().collect(), true);
                }
            }
            Some("MODULE.bazel.lock") => {
                server.bazel_client.clear_repo_mappings();
                server.loader.clear_repo_map_cache();
                server.fetched_repos.clear();
                server.prefetch_bcr_metadata(Vec::new(), Vec::new(), true);
            }
            Some(file_name) if file_name.ends_with(".MODULE.bazel") => {
                server.bazel_client.clear_repo_mappings();
                server.loader.clear_repo_map_cache();
                server.fetched_repos.clear();
                if server.has_bazel_init_err {
                    server.retry_bazel_init();
                }
                let dm = server.document_manager.read();
                let file_id = dm.lookup_by_path_buf(&path);
                let names = file_id
                    .and_then(|id| dm.get(id))
                    .map(|doc| extract_module_names_from_text(&doc.contents))
                    .unwrap_or_default();
                drop(dm);
                server.prefetch_bcr_metadata(names, file_id.into_iter().collect(), true);
            }
            Some(file_name) if starpls_bazel::is_build_file_name(file_name) => {
                server.refresh_all_workspace_targets();
            }
            _ => {}
        }
    }
    Ok(())
}
