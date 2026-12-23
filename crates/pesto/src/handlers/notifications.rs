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
    if is_virtual_builtin_uri(server, &params.text_document.uri) {
        return Ok(());
    }
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    server.document_manager.write().close(&path);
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
            Some(file_name) if pesto_bazel::is_build_file_name(file_name) => {
                server.refresh_all_workspace_targets();
                return Ok(());
            }
            Some(file_name)
                if file_name == ".bazelversion"
                    || pesto_bazel::is_bazeliskrc_file_name(file_name) =>
            {
                server.refresh_flag_catalog();
                return Ok(());
            }
            _ => return Ok(()),
        }
        server.bazel_client.clear_repo_mappings();
        server.loader.clear_repo_map_cache();
        server.analysis.invalidate_type_inference();
        server.fetched_repos.clear();
        let open_ids = server.document_manager.read().open_file_ids();
        server.force_analysis_for_files.extend(open_ids);
        server.spawn_repo_mapping_prefetch();
        if server.has_bazel_init_err {
            server.retry_bazel_init();
        }
        if is_module_bazel_path(&path) {
            let dm = server.document_manager.read();
            if let Some(file_id) = dm.lookup_by_path_buf(&path) {
                let names = dm
                    .get(file_id)
                    .map_or_default(|doc| extract_module_names_from_text(&doc.contents));
                drop(dm);
                server.prefetch_bcr_metadata(names, vec![file_id], true);
            }
        }
    }
    Ok(())
}

#[expect(clippy::unnecessary_wraps)]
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
                server.analysis.invalidate_type_inference();
                server.fetched_repos.clear();
                let open_ids = server.document_manager.read().open_file_ids();
                server.force_analysis_for_files.extend(open_ids);
                server.spawn_repo_mapping_prefetch();
                if server.has_bazel_init_err {
                    server.retry_bazel_init();
                }
                if is_module_bazel_path(&path) {
                    let dm = server.document_manager.read();
                    let file_id = dm.lookup_by_path_buf(&path);
                    let names = file_id
                        .and_then(|id| dm.get(id))
                        .map_or_default(|doc| extract_module_names_from_text(&doc.contents));
                    drop(dm);
                    server.prefetch_bcr_metadata(names, file_id.into_iter().collect(), true);
                }
            }
            Some("MODULE.bazel.lock") => {
                server.bazel_client.clear_repo_mappings();
                server.loader.clear_repo_map_cache();
                server.analysis.invalidate_type_inference();
                server.fetched_repos.clear();
                let open_ids = server.document_manager.read().open_file_ids();
                server.force_analysis_for_files.extend(open_ids);
                server.spawn_repo_mapping_prefetch();
                server.prefetch_bcr_metadata(Vec::new(), Vec::new(), true);
            }
            Some(file_name) if file_name.ends_with(".MODULE.bazel") => {
                server.bazel_client.clear_repo_mappings();
                server.loader.clear_repo_map_cache();
                server.analysis.invalidate_type_inference();
                server.fetched_repos.clear();
                let open_ids = server.document_manager.read().open_file_ids();
                server.force_analysis_for_files.extend(open_ids);
                server.spawn_repo_mapping_prefetch();
                if server.has_bazel_init_err {
                    server.retry_bazel_init();
                }
                let dm = server.document_manager.read();
                let file_id = dm.lookup_by_path_buf(&path);
                let names = file_id
                    .and_then(|id| dm.get(id))
                    .map_or_default(|doc| extract_module_names_from_text(&doc.contents));
                drop(dm);
                server.prefetch_bcr_metadata(names, file_id.into_iter().collect(), true);
            }
            Some(file_name) if pesto_bazel::is_build_file_name(file_name) => {
                server.refresh_all_workspace_targets();
            }
            Some(file_name)
                if file_name == ".bazelversion"
                    || pesto_bazel::is_bazeliskrc_file_name(file_name) =>
            {
                server.refresh_flag_catalog();
            }
            _ => {}
        }
    }
    Ok(())
}
