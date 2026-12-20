use std::collections::HashMap;
use std::fs;
use std::hash::BuildHasherDefault;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::path::MAIN_SEPARATOR;
use std::sync::Arc;

use anyhow::anyhow;
use anyhow::bail;
use crossbeam_channel::Sender;
use dashmap::DashMap;
use indexmap::IndexSet;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use rustc_hash::FxHasher;
use starpls_bazel::client::BazelClient;
use starpls_bazel::label::PartialParse;
use starpls_bazel::label::RepoKind;
use starpls_bazel::APIContext;
use starpls_bazel::Label;
use starpls_bazel::ParseError;
use starpls_bazel::{self};
use starpls_common::Dialect;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_common::LoadItemCandidate;
use starpls_common::LoadItemCandidateKind;
use starpls_common::ResolvedPath;
use starpls_ide::FileLoader;
use starpls_ide::LoadFileResult;

use crate::event_loop::FetchExternalRepoRequest;
use crate::event_loop::Task;

macro_rules! try_opt {
    ($expr:expr) => {
        match { $expr } {
            Some(res) => res,
            None => return Ok(None),
        }
    };
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum DocumentSource {
    Editor(i32),
    Disk,
}

impl From<Option<i32>> for DocumentSource {
    fn from(value: Option<i32>) -> Self {
        value.map(Self::Editor).unwrap_or(Self::Disk)
    }
}

/// Represents an active text document. Text documents may either be sourced from disk
/// or from the editor.
pub(crate) struct Document {
    pub(crate) contents: String,
    pub(crate) dialect: Dialect,
    pub(crate) info: Option<FileInfo>,
    pub(crate) source: DocumentSource,
}

impl Document {
    fn new(
        contents: String,
        dialect: Dialect,
        info: Option<FileInfo>,
        version: Option<i32>,
    ) -> Self {
        Self {
            contents,
            dialect,
            info,
            source: version.into(),
        }
    }
}

pub(crate) enum DocumentChangeKind {
    Create,
    Update,
}

/// A collection of documents.
pub(crate) struct DocumentManager {
    documents: HashMap<FileId, Document>,
    has_closed_or_opened_documents: bool,
    changed_file_ids: Vec<(FileId, DocumentChangeKind)>,
    path_interner: Arc<PathInterner>,
    workspace: PathBuf,
}

impl DocumentManager {
    pub(crate) fn new(path_interner: Arc<PathInterner>, workspace: PathBuf) -> Self {
        Self {
            documents: Default::default(),
            has_closed_or_opened_documents: false,
            changed_file_ids: Default::default(),
            path_interner,
            workspace,
        }
    }

    pub(crate) fn update_workspace(&mut self, workspace: PathBuf) {
        self.workspace = workspace;
    }

    pub(crate) fn open(&mut self, path: PathBuf, version: i32, contents: String) {
        // Create/update the document with the given contents.
        self.has_closed_or_opened_documents = true;
        let (ws_root, is_external) = self.workspace_for_path(&path);
        let (dialect, info) = match dialect_and_api_context_for_workspace_path(&ws_root, &path) {
            Some((dialect, api_context)) => (
                dialect,
                api_context.map(|api_context| FileInfo::Bazel {
                    api_context,
                    is_external,
                }),
            ),
            None => return,
        };
        let file_id = self.path_interner.intern_path(path);
        self.documents.insert(
            file_id,
            Document::new(contents, dialect, info, Some(version)),
        );
        self.changed_file_ids
            .push((file_id, DocumentChangeKind::Create));
    }

    fn workspace_for_path(&self, path: &Path) -> (PathBuf, bool) {
        if path.starts_with(&self.workspace) {
            return (self.workspace.clone(), false);
        }
        if let Ok(Some((root, _))) = starpls_bazel::resolve_workspace(path) {
            let is_external = path.components().any(|c| c.as_os_str() == "external")
                && root.starts_with(&self.workspace).eq(&false)
                && path.to_string_lossy().contains("/external/");
            return (root, is_external);
        }
        (self.workspace.clone(), true)
    }

    pub(crate) fn indexed_build_files(&self) -> Vec<(FileId, PathBuf, String)> {
        self.documents
            .iter()
            .filter_map(|(&file_id, doc)| {
                if matches!(
                    doc.info,
                    Some(FileInfo::Bazel {
                        api_context: APIContext::Build,
                        ..
                    })
                ) {
                    let path = self.path_interner.lookup_by_file_id(file_id);
                    Some((file_id, path, doc.contents.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    pub(crate) fn close(&mut self, path: &PathBuf) {
        if let Some(file_id) = self.path_interner.lookup_by_path_buf(path) {
            self.has_closed_or_opened_documents = true;
            if let Some(document) = self.documents.get_mut(&file_id) {
                document.source = DocumentSource::Disk;
            };
        }
    }

    pub(crate) fn modify(&mut self, file_id: FileId, contents: String, version: Option<i32>) {
        if let Some(document) = self.documents.get_mut(&file_id) {
            document.contents = contents;
            document.source = version.into();
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Update));
        };
    }

    pub(crate) fn take_changes(&mut self) -> (bool, Vec<(FileId, DocumentChangeKind)>) {
        let changed_documents = mem::take(&mut self.changed_file_ids);
        let has_opened_or_closed_documents = self.has_closed_or_opened_documents;
        self.has_closed_or_opened_documents = false;
        (has_opened_or_closed_documents, changed_documents)
    }

    pub(crate) fn get(&self, file_id: FileId) -> Option<&Document> {
        self.documents.get(&file_id)
    }

    pub(crate) fn lookup_by_file_id(&self, file_id: FileId) -> PathBuf {
        self.path_interner.lookup_by_file_id(file_id)
    }

    pub(crate) fn lookup_by_path_buf(&self, path: &PathBuf) -> Option<FileId> {
        self.path_interner.lookup_by_path_buf(path)
    }

    pub(crate) fn label_for_path(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.workspace).ok()?;
        let file_name = rel.file_name()?.to_str()?;
        let dir = rel
            .parent()
            .map(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"))
            .unwrap_or_default();
        Some(format!("//{}:{}", dir, file_name))
    }

    pub(crate) fn load_disk_file(&mut self, path: PathBuf, contents: String) {
        let (ws_root, is_external) = self.workspace_for_path(&path);
        let (dialect, info) = match dialect_and_api_context_for_workspace_path(&ws_root, &path) {
            Some((dialect, api_context)) => (
                dialect,
                api_context.map(|api_context| FileInfo::Bazel {
                    api_context,
                    is_external,
                }),
            ),
            None => return,
        };
        let file_id = self.path_interner.intern_path(path);
        if let Some(doc) = self.documents.get_mut(&file_id) {
            if matches!(doc.source, DocumentSource::Editor(_)) {
                return;
            }
            if doc.contents != contents {
                doc.contents = contents;
                self.changed_file_ids
                    .push((file_id, DocumentChangeKind::Update));
            }
        } else {
            self.documents
                .insert(file_id, Document::new(contents, dialect, info, None));
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Create));
        }
    }

    pub(crate) fn remove_disk_file(&mut self, path: &PathBuf) {
        if let Some(file_id) = self.path_interner.lookup_by_path_buf(path) {
            if let Some(doc) = self.documents.get_mut(&file_id) {
                if matches!(doc.source, DocumentSource::Disk) {
                    doc.contents.clear();
                    self.changed_file_ids
                        .push((file_id, DocumentChangeKind::Update));
                }
            }
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct PathInterner {
    map: RwLock<IndexSet<PathBuf, BuildHasherDefault<FxHasher>>>,
}

impl PathInterner {
    pub(crate) fn intern_path(&self, path: PathBuf) -> FileId {
        let index = self.map.write().insert_full(path).0;
        FileId(index as u32)
    }

    pub(crate) fn lookup_by_path_buf(&self, path: &PathBuf) -> Option<FileId> {
        self.map
            .read()
            .get_index_of(path)
            .map(|index| FileId(index as u32))
    }

    pub(crate) fn lookup_by_file_id(&self, file_id: FileId) -> PathBuf {
        self.map
            .read()
            .get_index(file_id.0 as usize)
            .expect("unknown file_id")
            .clone()
    }
}

struct LoaderWorkspaceInfo {
    workspace: PathBuf,
    workspace_name: Option<String>,
    external_output_base: PathBuf,
    bzlmod_enabled: bool,
}

pub(crate) struct DefaultFileLoader {
    bazel_client: Arc<dyn BazelClient>,
    interner: Arc<PathInterner>,
    info: RwLock<LoaderWorkspaceInfo>,
    cached_load_results: DashMap<String, PathBuf>,
    reverse_repo_map: RwLock<Option<FxHashMap<String, String>>>,
    fetch_repo_sender: Sender<Task>,
}

impl DefaultFileLoader {
    pub(crate) fn new(
        bazel_client: Arc<dyn BazelClient>,
        interner: Arc<PathInterner>,
        workspace: PathBuf,
        workspace_name: Option<String>,
        external_output_base: PathBuf,
        fetch_repo_sender: Sender<Task>,
        bzlmod_enabled: bool,
    ) -> Self {
        Self {
            bazel_client,
            interner,
            info: RwLock::new(LoaderWorkspaceInfo {
                workspace,
                workspace_name,
                external_output_base,
                bzlmod_enabled,
            }),
            cached_load_results: Default::default(),
            reverse_repo_map: RwLock::new(None),
            fetch_repo_sender,
        }
    }

    pub(crate) fn update_workspace_info(
        &self,
        workspace: PathBuf,
        workspace_name: Option<String>,
        external_output_base: PathBuf,
        bzlmod_enabled: bool,
    ) {
        *self.info.write() = LoaderWorkspaceInfo {
            workspace,
            workspace_name,
            external_output_base,
            bzlmod_enabled,
        };
        self.cached_load_results.clear();
        *self.reverse_repo_map.write() = None;
    }

    pub(crate) fn clear_repo_map_cache(&self) {
        self.cached_load_results.clear();
        *self.reverse_repo_map.write() = None;
    }

    fn apparent_repo_for_canonical(&self, canonical: &str) -> Option<String> {
        if let Some(ref map) = *self.reverse_repo_map.read() {
            return map.get(canonical).cloned();
        }
        let mapping = self.bazel_client.dump_repo_mapping("").ok()?;
        let mut reverse = FxHashMap::default();
        for (apparent, canon) in mapping {
            if !apparent.is_empty() && !canon.is_empty() {
                reverse.entry(canon).or_insert(apparent);
            }
        }
        let found = reverse.get(canonical).cloned();
        *self.reverse_repo_map.write() = Some(reverse);
        found
    }

    fn maybe_fetch_repo_for_label(&self, label: &Label, from: FileId) {
        if !label.has_leading_slashes() || label.repo().is_empty() {
            return;
        }
        let (external_output_base, bzlmod_enabled) = {
            let info = self.info.read();
            (info.external_output_base.clone(), info.bzlmod_enabled)
        };
        let canonical = match label.kind() {
            RepoKind::Canonical => Some(label.repo().to_string()),
            RepoKind::Apparent if bzlmod_enabled => {
                let from_path = self.interner.lookup_by_file_id(from);
                self.repo_for_path(&from_path).and_then(|from_repo| {
                    self.bazel_client
                        .resolve_repo_from_mapping(label.repo(), &from_repo)
                        .ok()
                        .flatten()
                })
            }
            RepoKind::Apparent => Some(label.repo().to_string()),
            RepoKind::Current => None,
        };
        if let Some(repo) = canonical {
            if !repo.is_empty()
                && !external_output_base
                    .join(&repo)
                    .try_exists()
                    .ok()
                    .unwrap_or_default()
            {
                let _ = self.fetch_repo_sender.send(Task::FetchExternalRepoRequest(
                    FetchExternalRepoRequest {
                        file_id: from,
                        repo,
                    },
                ));
            }
        }
    }

    fn make_cache_key(&self, repo_kind: &RepoKind, path: &str, from: FileId) -> String {
        format!("{:?}-{:?}-{:?}", repo_kind, path, from.0)
    }

    fn read_cache_result(&self, repo_kind: &RepoKind, path: &str, from: FileId) -> Option<PathBuf> {
        let key = self.make_cache_key(repo_kind, path, from);
        self.cached_load_results
            .get(&key)
            .map(|path_buf| path_buf.clone())
    }

    fn record_cache_result(
        &self,
        repo_kind: &RepoKind,
        path: &str,
        from: FileId,
        resolved_path: PathBuf,
    ) {
        let key = self.make_cache_key(repo_kind, path, from);
        self.cached_load_results.insert(key, resolved_path);
    }
}

struct ResolvedLabel {
    resolved_path: PathBuf,
    canonical_repo: Option<String>,
}

impl DefaultFileLoader {
    fn resolve_label(&self, label: &Label, from: FileId) -> anyhow::Result<Option<ResolvedLabel>> {
        let (workspace, workspace_name, external_output_base, bzlmod_enabled) = {
            let info = self.info.read();
            (
                info.workspace.clone(),
                info.workspace_name.clone(),
                info.external_output_base.clone(),
                info.bzlmod_enabled,
            )
        };
        let repo_kind = label.kind();
        let mut canonical_repo_res = None;
        let (root, package) = match &repo_kind {
            RepoKind::Apparent if bzlmod_enabled => {
                let from_path = self.interner.lookup_by_file_id(from);
                let from_repo = try_opt!(self.repo_for_path(&from_path));
                let canonical_repo = self
                    .bazel_client
                    .resolve_repo_from_mapping(label.repo(), &from_repo)?;
                match canonical_repo {
                    Some(canonical_repo) => (
                        if canonical_repo.is_empty() {
                            workspace.clone()
                        } else {
                            canonical_repo_res = Some(canonical_repo.clone());
                            external_output_base.join(canonical_repo)
                        },
                        PathBuf::new(),
                    ),
                    None => {
                        bail!(
                            "Could not resolve repository \"{}{}\" from current repository mapping",
                            match label.kind() {
                                RepoKind::Canonical => "@@",
                                _ => "@",
                            },
                            label.repo()
                        )
                    }
                }
            }
            RepoKind::Canonical | RepoKind::Apparent => {
                if !label.repo().is_empty() {
                    canonical_repo_res = Some(label.repo().to_string());
                }

                if workspace_name.as_deref() == Some(label.repo()) || label.repo().is_empty() {
                    (workspace.clone(), PathBuf::new())
                } else {
                    (external_output_base.join(label.repo()), PathBuf::new())
                }
            }
            RepoKind::Current => {
                // Find the Bazel workspace root.
                let from_path = self.interner.lookup_by_file_id(from);
                match starpls_bazel::resolve_workspace(from_path)? {
                    Some(root) => root,
                    None => {
                        bail!("not in a Bazel workspace")
                    }
                }
            }
        };

        // Loading targets using a relative label causes them to be resolved from the closest package to the importing file.
        let resolved_path = if label.is_relative() {
            package
        } else {
            root.join(label.package())
        };

        Ok(Some(ResolvedLabel {
            resolved_path,
            canonical_repo: canonical_repo_res,
        }))
    }

    fn maybe_intern_file(
        &self,
        path: PathBuf,
        from: FileId,
        fetch_repo_on_err: Option<String>,
    ) -> anyhow::Result<(FileId, Option<String>)> {
        // If we've already interned this file, then simply return the file id.
        let (file_id, contents) = match self.interner.lookup_by_path_buf(&path) {
            Some(file_id) => (file_id, None),
            None => {
                let contents = match fs::read_to_string(&path) {
                    Ok(contents) => contents,
                    Err(err) => {
                        if let Some(canonical_repo) = fetch_repo_on_err {
                            if !self
                                .info
                                .read()
                                .external_output_base
                                .join(&canonical_repo)
                                .try_exists()
                                .ok()
                                .unwrap_or_default()
                            {
                                let _ = self.fetch_repo_sender.send(
                                    Task::FetchExternalRepoRequest(FetchExternalRepoRequest {
                                        file_id: from,
                                        repo: canonical_repo,
                                    }),
                                );
                            }
                        }
                        return Err(err.into());
                    }
                };

                (self.interner.intern_path(path), Some(contents))
            }
        };

        Ok((file_id, contents))
    }

    fn repo_for_path(&self, path: &Path) -> Option<String> {
        let info = self.info.read();
        match path.strip_prefix(&info.external_output_base) {
            Ok(stripped) => stripped
                .components()
                .next()
                .as_ref()
                .and_then(|component| component.as_os_str().to_str())
                .map(str::to_string),
            Err(_) => {
                if path.starts_with(&info.workspace) {
                    Some(String::new())
                } else {
                    None
                }
            }
        }
    }
}

impl FileLoader for DefaultFileLoader {
    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>> {
        if dialect != Dialect::Bazel {
            return Ok(None);
        }

        // Parse the load path as a Bazel label.
        let label = match Label::parse(path) {
            Ok(label) => label,
            Err(err) => return Err(anyhow!("error parsing label: {}", err.err)),
        };

        let resolved_label = try_opt!(self.resolve_label(&label, from)?);
        let maybe_file_path = resolved_label.resolved_path.join(label.target());
        let res = if fs::metadata(&maybe_file_path)
            .ok()
            .map(|metadata| metadata.is_file())
            .unwrap_or_default()
        {
            ResolvedPath::Source {
                path: maybe_file_path.canonicalize().unwrap_or(maybe_file_path),
            }
        } else {
            if label.target().is_empty() {
                return Ok(None);
            }

            let build_file = try_opt!(find_build_file(&resolved_label.resolved_path));
            let path = resolved_label.resolved_path.join(build_file);
            let path = path.canonicalize().unwrap_or(path);

            // If we've already interned this file, then simply return the file id.
            let (build_file, contents) =
                self.maybe_intern_file(path, from, resolved_label.canonical_repo)?;

            ResolvedPath::BuildTarget {
                build_file,
                target: label.target().to_string(),
                contents,
            }
        };

        Ok(Some(res))
    }

    fn load_file(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<LoadFileResult>> {
        let (path, info, canonical_repo) = match dialect {
            Dialect::Standard => {
                // Find the importing file's directory.
                let mut from_path = self.interner.lookup_by_file_id(from);
                assert!(from_path.pop());

                // Resolve the given path relative to the importing file's directory.
                (from_path.join(path).canonicalize()?, None, None)
            }
            Dialect::Bazel => {
                // Parse the load path as a Bazel label.
                let label = match Label::parse(path) {
                    Ok(label) => label,
                    Err(err) => {
                        self.maybe_fetch_repo_for_label(&err.partial, from);
                        return Err(anyhow!("error parsing label: {}", err.err));
                    }
                };

                // Only .bzl and .scl files can be loaded.
                let is_scl = label.target().ends_with(".scl");
                if !label.target().ends_with(".bzl") && !is_scl {
                    self.maybe_fetch_repo_for_label(&label, from);
                    bail!("cannot load a non-bzl file");
                }

                let repo_kind = label.kind();
                let (resolved_path, canonical_repo) =
                    match self.read_cache_result(&repo_kind, path, from) {
                        Some(path) => (path, None),
                        None => {
                            let res = try_opt!(self.resolve_label(&label, from)?);
                            let resolved_path = res.resolved_path.join(label.target());
                            self.record_cache_result(&repo_kind, path, from, resolved_path.clone());
                            (resolved_path, res.canonical_repo)
                        }
                    };

                // Compute `is_external` before canonicalizing so vendored external repos keep
                // their external classification even when symlinks resolve into the workspace.
                let is_external = !resolved_path.starts_with(&self.info.read().workspace);
                let resolved_path = resolved_path.canonicalize().unwrap_or(resolved_path);
                let api_context = if is_scl {
                    APIContext::Scl
                } else {
                    APIContext::Bzl
                };
                (
                    resolved_path,
                    Some(FileInfo::Bazel {
                        api_context,
                        is_external,
                    }),
                    canonical_repo,
                )
            }
        };

        let (file_id, contents) = self.maybe_intern_file(path, from, canonical_repo)?;
        Ok(Some(LoadFileResult {
            file_id,
            dialect,
            info,
            contents,
        }))
    }

    fn list_load_candidates(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        let from_path = self.interner.lookup_by_file_id(from);
        match dialect {
            Dialect::Standard => {
                let from_dir = from_path.parent().unwrap();
                let has_trailing_slash = path.ends_with(MAIN_SEPARATOR);
                let mut path = from_dir.join(path);
                if !has_trailing_slash && !path.pop() {
                    return Ok(None);
                }

                let path = path.canonicalize()?;
                let mut candidates = vec![];
                let readdir = fs::read_dir(path)?;

                for entry in readdir {
                    let entry = entry?;
                    let file_type = entry.file_type()?;
                    if file_type.is_file() {
                        if let Some(name) = entry.file_name().to_str() {
                            if name.ends_with(".star") || name.ends_with(".sky") {
                                candidates.push(LoadItemCandidate {
                                    kind: LoadItemCandidateKind::File,
                                    path: name.to_string(),
                                    replace_trailing_slash: false,
                                })
                            }
                        }
                    }
                }

                Ok(Some(candidates))
            }
            Dialect::Bazel => {
                // Determine the loading file's workspace root and package.
                let (mut root, package) = try_opt!(starpls_bazel::resolve_workspace(
                    self.interner.lookup_by_file_id(from),
                )?);
                let (label, err) = match Label::parse(path) {
                    Ok(label) => (label, None),
                    Err(PartialParse { partial, err }) => (partial, Some(err)),
                };

                let (workspace, workspace_name, external_output_base, bzlmod_enabled) = {
                    let info = self.info.read();
                    (
                        info.workspace.clone(),
                        info.workspace_name.clone(),
                        info.external_output_base.clone(),
                        info.bzlmod_enabled,
                    )
                };

                if !label.has_leading_slashes()
                    && !label.is_relative()
                    && err != Some(ParseError::InvalidRepo)
                {
                    return Ok(match label.kind() {
                        RepoKind::Apparent if bzlmod_enabled => Some(
                            self.bazel_client
                                .repo_mapping_keys("")?
                                .into_iter()
                                .map(|repo| LoadItemCandidate {
                                    kind: LoadItemCandidateKind::Directory,
                                    path: repo.to_string(),
                                    replace_trailing_slash: false,
                                })
                                .collect(),
                        ),
                        RepoKind::Canonical | RepoKind::Apparent => Some(
                            fs::read_dir(&external_output_base)?
                                .filter_map(|entry| {
                                    let entry = entry.ok()?;
                                    entry.file_type().ok()?.is_dir().then(|| LoadItemCandidate {
                                        kind: LoadItemCandidateKind::Directory,
                                        path: entry.file_name().to_string_lossy().to_string(),
                                        replace_trailing_slash: false,
                                    })
                                })
                                .chain(workspace_name.as_ref().map(|name| LoadItemCandidate {
                                    kind: LoadItemCandidateKind::Directory,
                                    path: name.clone(),
                                    replace_trailing_slash: false,
                                }))
                                .collect(),
                        ),
                        _ => None,
                    });
                }

                let mut canonical_repo_for_fetch = None;
                match label.kind() {
                    RepoKind::Apparent if bzlmod_enabled => {
                        let from_repo = try_opt!(self.repo_for_path(&from_path));
                        let canonical_repo = try_opt!(self
                            .bazel_client
                            .resolve_repo_from_mapping(label.repo(), &from_repo)?);
                        root = if canonical_repo.is_empty() {
                            workspace.clone()
                        } else {
                            canonical_repo_for_fetch = Some(canonical_repo.clone());
                            external_output_base.join(canonical_repo)
                        };
                    }
                    RepoKind::Canonical | RepoKind::Apparent => {
                        root = if workspace_name.as_deref() == Some(label.repo())
                            || label.repo().is_empty()
                        {
                            workspace.clone()
                        } else {
                            canonical_repo_for_fetch = Some(label.repo().to_string());
                            external_output_base.join(label.repo())
                        };
                    }
                    RepoKind::Current => {}
                }

                let res = match err {
                    Some(ParseError::EmptyPackage) => {
                        // An empty package usually indicates that the user is about to
                        // starting typing the package name.
                        read_dir_packages_and_targets(root.clone(), false).map(Some)
                    }

                    Some(ParseError::EmptyTarget) => {
                        // Same logic as above, but for the target.
                        read_dir_targets(if label.is_relative() {
                            package
                        } else {
                            root.join(label.package())
                        })
                        .map(Some)
                    }

                    Some(ParseError::InvalidPackageEndingSlash) | None => {
                        // TODO(withered-magic): Handle targets like in `//foo:bar/baz.bzl`.
                        if label.is_relative() {
                            // If the label is relative, check for target candidates in the current package.
                            read_dir_targets(package).map(Some)
                        } else if !label.target().is_empty() && !label.has_target_shorthand() {
                            // Check for target candidates in the label's package.
                            let package_dir = root.join(label.package());
                            let (target_dir, _) =
                                try_opt!(strip_slashes_or_pop_dir(label.target()));
                            read_dir_targets(package_dir.join(target_dir)).map(Some)
                        } else {
                            // Otherwise, find package candidates.
                            let (package_dir, has_trailing_slash) =
                                try_opt!(strip_slashes_or_pop_dir(label.package()));
                            read_dir_packages_and_targets(
                                root.join(package_dir),
                                has_trailing_slash,
                            )
                            .map(Some)
                        }
                    }

                    _ => {
                        // Don't offer completions for any other parsing errors.
                        Ok(None)
                    }
                };
                if res.is_err() {
                    if let Some(repo) = canonical_repo_for_fetch {
                        if !root.try_exists().ok().unwrap_or_default() {
                            let _ = self.fetch_repo_sender.send(Task::FetchExternalRepoRequest(
                                FetchExternalRepoRequest {
                                    file_id: from,
                                    repo,
                                },
                            ));
                        }
                    }
                }
                res
            }
        }
    }

    fn resolve_build_file(&self, file_id: FileId) -> Option<String> {
        let path = self.interner.lookup_by_file_id(file_id);
        let workspace = self.info.read().workspace.clone();
        let rel = if let Ok(rel) = path.strip_prefix(&workspace) {
            rel.to_path_buf()
        } else {
            let (ws_root, _) = starpls_bazel::resolve_workspace(&path).ok()??;
            path.strip_prefix(&ws_root).ok()?.to_path_buf()
        };
        if starpls_bazel::is_build_file_name(&rel.file_name()?.to_string_lossy()) {
            Some(rel.parent()?.to_string_lossy().to_string())
        } else {
            None
        }
    }

    fn resolve_file_label(&self, file_id: FileId) -> Option<String> {
        let path = self.interner.lookup_by_file_id(file_id);
        let (workspace, external_output_base) = {
            let info = self.info.read();
            (info.workspace.clone(), info.external_output_base.clone())
        };
        if let Ok(rel) = path.strip_prefix(&workspace) {
            let file_name = rel.file_name()?.to_str()?;
            let dir = rel
                .parent()
                .map(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"))
                .unwrap_or_default();
            return Some(format!("//{}:{}", dir, file_name));
        }
        if let Ok(stripped) = path.strip_prefix(&external_output_base) {
            let mut components = stripped.components();
            let canonical = components.next()?.as_os_str().to_str()?;
            let apparent = self.apparent_repo_for_canonical(canonical)?;
            let rel = components.as_path();
            let file_name = rel.file_name()?.to_str()?;
            let dir = rel
                .parent()
                .map(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"))
                .unwrap_or_default();
            return Some(format!("@{}//{}:{}", apparent, dir, file_name));
        }
        let (ws_root, _) = starpls_bazel::resolve_workspace(&path).ok()??;
        let rel = path.strip_prefix(&ws_root).ok()?;
        let file_name = rel.file_name()?.to_str()?;
        let dir = rel
            .parent()
            .map(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"))
            .unwrap_or_default();
        Some(format!("//{}:{}", dir, file_name))
    }

    fn resolve_package_dir(&self, file_id: FileId) -> Option<PathBuf> {
        self.interner
            .lookup_by_file_id(file_id)
            .parent()
            .map(Path::to_path_buf)
    }
}

fn read_dir_packages_and_targets(
    path: impl AsRef<Path>,
    has_trailing_slash: bool,
) -> anyhow::Result<Vec<LoadItemCandidate>> {
    Ok(fs::read_dir(path)?
        .flatten()
        .filter_map(|entry| {
            entry
                .file_type()
                .map(|file_type| (file_type, entry.file_name()))
                .ok()
        })
        .filter_map(|(file_type, file_name)| {
            file_name.to_str().and_then(|file_name| {
                let (kind, path, replace_trailing_slash) = if file_type.is_dir() {
                    (
                        LoadItemCandidateKind::Directory,
                        file_name.to_string(),
                        false,
                    )
                } else if file_name.ends_with(".bzl") || file_name.ends_with(".scl") {
                    (
                        LoadItemCandidateKind::File,
                        format!(":{}", file_name),
                        has_trailing_slash,
                    )
                } else {
                    return None;
                };
                Some(LoadItemCandidate {
                    kind,
                    path,
                    replace_trailing_slash,
                })
            })
        })
        .collect())
}

fn read_dir_targets(path: impl AsRef<Path>) -> anyhow::Result<Vec<LoadItemCandidate>> {
    Ok(fs::read_dir(path)?
        .flatten()
        .filter_map(|entry| {
            entry
                .file_type()
                .map(|file_type| (file_type, entry.file_name()))
                .ok()
        })
        .filter_map(|(file_type, file_name)| {
            file_name.to_str().and_then(|file_name| {
                Some(LoadItemCandidate {
                    kind: if file_type.is_dir() {
                        LoadItemCandidateKind::Directory
                    } else if file_name.ends_with(".bzl") || file_name.ends_with(".scl") {
                        LoadItemCandidateKind::File
                    } else {
                        return None;
                    },
                    path: file_name.to_string(),
                    replace_trailing_slash: false,
                })
            })
        })
        .collect())
}

fn find_build_file(path: impl AsRef<Path>) -> Option<String> {
    fs::read_dir(path)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let file_name = file_name.to_str()?;
            Some((build_file_name_priority(file_name)?, file_name.to_string()))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, file_name)| file_name)
}

fn build_file_name_priority(file_name: &str) -> Option<u8> {
    match file_name {
        "BUILD.bazel" => Some(0),
        "BUILD" => Some(1),
        file_name if starpls_bazel::is_build_file_name(file_name) => Some(2),
        _ => None,
    }
}

fn strip_slashes_or_pop_dir(input: &str) -> Option<(PathBuf, bool)> {
    Some(if input.ends_with('/') {
        (PathBuf::from(input.trim_end_matches('/')), true)
    } else {
        let mut target_dir = PathBuf::from(input);
        if !target_dir.pop() {
            return None;
        }
        (target_dir, false)
    })
}

pub(crate) fn dialect_and_api_context_for_workspace_path(
    workspace: impl AsRef<Path>,
    path: impl AsRef<Path>,
) -> Option<(Dialect, Option<APIContext>)> {
    let path = path.as_ref();
    let basename = path.file_name().and_then(|name| name.to_str())?;
    Some(match basename {
        "REPO.bazel" => (Dialect::Bazel, Some(APIContext::Repo)),
        "VENDOR.bazel" => (Dialect::Bazel, Some(APIContext::Vendor)),
        "MODULE.bazel" => (Dialect::Bazel, Some(APIContext::Module)),
        path if path.ends_with(".MODULE.bazel") => (Dialect::Bazel, Some(APIContext::Module)),
        "WORKSPACE" | "WORKSPACE.bazel" | "WORKSPACE.bzlmod" => {
            (Dialect::Bazel, Some(APIContext::Workspace))
        }
        path if starpls_bazel::is_build_file_name(path) => {
            (Dialect::Bazel, Some(APIContext::Build))
        }
        path if path.ends_with(".cquery") || path.ends_with(".query.bzl") => {
            (Dialect::Bazel, Some(APIContext::Cquery))
        }
        _ => match path.extension().and_then(|ext| ext.to_str()) {
            Some("bzl") => (Dialect::Bazel, Some(APIContext::Bzl)),
            Some("scl") => (Dialect::Bazel, Some(APIContext::Scl)),
            _ => {
                if path == workspace.as_ref().join("tools/build_rules/prelude_bazel") {
                    (Dialect::Bazel, Some(APIContext::Prelude))
                } else {
                    (Dialect::Standard, None)
                }
            }
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_file_name_priorities() {
        assert_eq!(build_file_name_priority("BUILD.bazel"), Some(0));
        assert_eq!(build_file_name_priority("BUILD"), Some(1));
        assert_eq!(build_file_name_priority("BUILD.foo"), Some(2));
        assert_eq!(build_file_name_priority("foo.BUILD"), Some(2));
        assert_eq!(build_file_name_priority("foo.BUILD.bazel"), Some(2));
        assert_eq!(build_file_name_priority("fooBUILD"), None);
    }

    #[test]
    fn build_variants_are_bazel_build_files() {
        let workspace = Path::new("/workspace");

        for path in [
            "/workspace/pkg/BUILD",
            "/workspace/pkg/BUILD.bazel",
            "/workspace/pkg/BUILD.foo",
            "/workspace/pkg/foo.BUILD",
            "/workspace/pkg/foo.BUILD.bazel",
        ] {
            assert_eq!(
                dialect_and_api_context_for_workspace_path(workspace, path),
                Some((Dialect::Bazel, Some(APIContext::Build))),
                "{path}",
            );
        }
        assert_eq!(
            dialect_and_api_context_for_workspace_path(workspace, "/workspace/pkg/BUILDING"),
            Some((Dialect::Standard, None))
        );
    }
}
