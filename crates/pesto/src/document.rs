use std::collections::HashMap;
use std::fs;
use std::hash::BuildHasherDefault;
use std::mem;
use std::path::MAIN_SEPARATOR;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::anyhow;
use anyhow::bail;
use crossbeam_channel::Sender;
use dashmap::DashMap;
use indexmap::IndexSet;
use parking_lot::Mutex;
use parking_lot::RwLock;
use pesto_bazel::APIContext;
use pesto_bazel::Label;
use pesto_bazel::ParseError;
use pesto_bazel::client::BazelClient;
use pesto_bazel::label::PartialParse;
use pesto_bazel::label::RepoKind;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::LoadItemCandidate;

#[expect(clippy::case_sensitive_file_extension_comparisons)]
fn is_starlark_load_file(name: &str) -> bool {
    name.ends_with(".bzl") || name.ends_with(".scl")
}

#[expect(clippy::case_sensitive_file_extension_comparisons)]
fn is_scl_file(name: &str) -> bool {
    name.ends_with(".scl")
}
use pesto_common::LoadItemCandidateKind;
use pesto_common::ResolvedPath;
use pesto_ide::FileLoader;
use pesto_ide::LoadFileResult;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use rustc_hash::FxHasher;

use crate::event_loop::FetchExternalRepoRequest;
use crate::event_loop::Task;
use crate::workspace::api_context_for_workspace_path;
use crate::workspace::classify;
use crate::workspace::is_inside_dir;
use crate::workspace::is_strictly_inside_workspace;

/// Effective contents, including any open editor overlay.
pub(crate) struct Document {
    pub(crate) contents: String,
    pub(crate) info: FileInfo,
}

pub(crate) enum DocumentChangeKind {
    Create,
    Update,
    Remove,
}

/// A version is only unique within one didOpen/didClose session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DocumentStamp {
    pub(crate) file_id: FileId,
    pub(crate) version: i32,
    session: u64,
}

struct OpenSession {
    uri: Option<lsp_types::Uri>,
    id: u64,
    version: i32,
    // Preserve the last known disk state independently of the editor overlay.
    disk: Option<String>,
}

/// A collection of documents.
pub(crate) struct DocumentManager {
    pub(crate) ignored: crate::workspace::IgnoreRules,
    documents: HashMap<FileId, Document>,
    sessions: FxHashMap<FileId, OpenSession>,
    next_session: u64,
    has_closed_or_opened_documents: bool,
    changed_file_ids: Vec<(FileId, DocumentChangeKind)>,
    path_interner: Arc<PathInterner>,
    workspace: PathBuf,
    external_output_base: PathBuf,
}

impl DocumentManager {
    pub(crate) fn new(
        path_interner: Arc<PathInterner>,
        workspace: PathBuf,
        external_output_base: PathBuf,
    ) -> Self {
        Self {
            documents: Default::default(),
            ignored: Default::default(),
            sessions: Default::default(),
            next_session: 0,
            has_closed_or_opened_documents: false,
            changed_file_ids: Default::default(),
            path_interner,
            workspace,
            external_output_base,
        }
    }

    pub(crate) fn update_workspace(&mut self, workspace: PathBuf, external_output_base: PathBuf) {
        self.workspace = workspace;
        self.external_output_base = external_output_base;
    }

    pub(crate) fn open_editor(&mut self, path: PathBuf, document: lsp_types::TextDocumentItem) {
        let path = self.path_interner.editor_path(path, &self.workspace);
        self.open(path.clone(), document.version, document.text);
        if let Some(id) = self.lookup_by_path_buf(&path)
            && let Some(session) = self.sessions.get_mut(&id)
        {
            session.uri = Some(document.uri);
            // didOpen can win the race with discovery or arrive with indexing
            // disabled. A matching BUILD buffer can use Bazel's disk evidence.
            if session.disk.is_none() && self.documents[&id].info.api_context == APIContext::Build {
                session.disk = fs::read_to_string(&path).ok();
            }
        }
    }

    pub(crate) fn has_draft(&self, id: FileId) -> bool {
        self.sessions.get(&id).is_some_and(|session| {
            self.documents
                .get(&id)
                .is_some_and(|doc| session.disk.as_deref() != Some(doc.contents.as_str()))
        })
    }

    pub(crate) fn saved(&mut self, path: &PathBuf) -> Option<PathBuf> {
        let id = self.lookup_by_path_buf(path)?;
        if let Some(session) = self.sessions.get_mut(&id)
            && let Some(document) = self.documents.get(&id)
            && document.info.api_context == APIContext::Build
        {
            session.disk = Some(document.contents.clone());
        }
        Some(self.lookup_by_file_id(id))
    }

    pub(crate) fn uri(&self, id: FileId) -> Option<lsp_types::Uri> {
        self.sessions
            .get(&id)
            .and_then(|s| s.uri.clone())
            .or_else(|| crate::convert::url_from_path_buf(self.lookup_by_file_id(id)))
    }

    pub(crate) fn open(&mut self, path: PathBuf, version: i32, contents: String) {
        let (ws_root, is_external) = self.workspace_for_path(&path);
        let Some(api_context) = api_context_for_workspace_path(&ws_root, &path) else {
            return;
        };
        let info = FileInfo {
            api_context,
            is_external,
        };
        let file_id = self.path_interner.intern_path(path);
        let disk = if let Some(doc) = self.documents.get_mut(&file_id) {
            doc.info = info;
            let previous = mem::replace(&mut doc.contents, contents);
            if doc.contents != previous {
                self.changed_file_ids
                    .push((file_id, DocumentChangeKind::Update));
            }
            // Duplicate didOpen starts a new session but never promotes a draft to disk.
            self.sessions
                .remove(&file_id)
                .map_or(Some(previous), |session| session.disk)
        } else {
            self.documents.insert(file_id, Document { contents, info });
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Create));
            None
        };
        self.has_closed_or_opened_documents = true;
        self.next_session += 1;
        self.sessions.insert(
            file_id,
            OpenSession {
                id: self.next_session,
                uri: None,
                version,
                disk,
            },
        );
    }

    fn workspace_for_path(&self, path: &Path) -> (PathBuf, bool) {
        classify(path, &self.workspace, &self.external_output_base)
    }

    pub(crate) fn open_build_files(&self) -> Vec<PathBuf> {
        self.sessions
            .keys()
            .filter(|id| {
                self.documents
                    .get(id)
                    .is_some_and(|doc| doc.info.api_context == APIContext::Build)
            })
            .map(|&id| self.lookup_by_file_id(id))
            .collect()
    }

    pub(crate) fn rc_file_ids(&self) -> Vec<FileId> {
        self.documents
            .iter()
            .filter_map(|(&file_id, doc)| (!doc.info.api_context.is_starlark()).then_some(file_id))
            .collect()
    }

    pub(crate) fn open_file_ids(&self) -> Vec<FileId> {
        self.sessions.keys().copied().collect()
    }

    pub(crate) fn stamp(&self, file_id: FileId) -> Option<DocumentStamp> {
        let session = self.sessions.get(&file_id)?;
        Some(DocumentStamp {
            file_id,
            version: session.version,
            session: session.id,
        })
    }

    pub(crate) fn open_versions(&self) -> FxHashMap<FileId, i32> {
        self.sessions
            .iter()
            .map(|(&id, session)| (id, session.version))
            .collect()
    }

    pub(crate) fn close(&mut self, path: &PathBuf) {
        let Some(file_id) = self.path_interner.lookup_by_path_buf(path) else {
            return;
        };
        let Some(session) = self.sessions.remove(&file_id) else {
            return;
        };
        self.has_closed_or_opened_documents = true;

        let original = self.lookup_by_file_id(file_id);
        let path = &original;
        if self.ignored.ignored_event(&self.workspace, path) {
            self.unindex(file_id);
            return;
        }
        // A save or external write may not have produced a watcher notification yet.
        let disk = match fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                log::warn!("could not refresh {} on close: {err}", path.display());
                session.disk
            }
        };
        match disk {
            Some(contents) => self.load_disk_file(path.clone(), contents),
            None => self.remove_disk_file(path),
        }
    }

    pub(crate) fn modify(&mut self, file_id: FileId, contents: String, version: i32) {
        if let Some(session) = self.sessions.get_mut(&file_id)
            && version > session.version
            && let Some(document) = self.documents.get_mut(&file_id)
        {
            document.contents = contents;
            session.version = version;
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Update));
        }
    }

    pub(crate) fn take_changes(&mut self) -> (bool, Vec<(FileId, DocumentChangeKind)>) {
        (
            mem::take(&mut self.has_closed_or_opened_documents),
            mem::take(&mut self.changed_file_ids),
        )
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
        let root = self.workspace_for_path(path).0;
        let rel = path.strip_prefix(&root).ok()?;
        let file_name = rel.file_name()?.to_str()?;
        let dir = rel
            .parent()
            .map_or_default(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"));
        Some(format!("//{dir}:{file_name}"))
    }

    fn unindex(&mut self, id: FileId) {
        self.documents.remove(&id);
        self.changed_file_ids.push((id, DocumentChangeKind::Remove));
    }

    pub(crate) fn apply_ignore_rules(&mut self, rules: crate::workspace::IgnoreRules) {
        let removed: Vec<_> = self
            .documents
            .keys()
            .copied()
            .filter(|id| {
                !self.sessions.contains_key(id) && rules.contains(&self.lookup_by_file_id(*id))
            })
            .collect();
        for id in removed {
            self.unindex(id);
        }
        self.ignored = rules;
    }

    pub(crate) fn load_indexed_file(&mut self, path: PathBuf, contents: String) {
        // A watcher or editor notification can arrive after this file was read by the indexer.
        if self
            .path_interner
            .lookup_by_path_buf(&path)
            .is_some_and(|id| {
                self.documents.contains_key(&id) || self.path_interner.missing.read().contains(&id)
            })
        {
            return;
        }
        self.load_disk_file(path, contents);
    }

    pub(crate) fn load_disk_file(&mut self, path: PathBuf, contents: String) {
        let (ws_root, is_external) = self.workspace_for_path(&path);
        let Some(api_context) = api_context_for_workspace_path(&ws_root, &path) else {
            return;
        };
        let info = FileInfo {
            api_context,
            is_external,
        };
        let file_id = self.path_interner.intern_path(path);
        if let Some(doc) = self.documents.get_mut(&file_id) {
            if let Some(session) = self.sessions.get_mut(&file_id) {
                session.disk = Some(contents);
                return;
            }
            if doc.contents != contents {
                doc.contents = contents;
                self.changed_file_ids
                    .push((file_id, DocumentChangeKind::Update));
            }
        } else {
            self.documents.insert(file_id, Document { contents, info });
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Create));
        }
    }

    pub(crate) fn remove_disk_file(&mut self, path: &PathBuf) {
        let Some(file_id) = self.path_interner.lookup_by_path_buf(path) else {
            return;
        };
        if let Some(session) = self.sessions.get_mut(&file_id) {
            session.disk = None;
        } else {
            self.documents.remove(&file_id);
            self.path_interner.missing.write().insert(file_id);
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Remove));
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct PathInterner {
    aliases: RwLock<FxHashMap<PathBuf, PathBuf>>,
    // IDs remain stable across deletion/recreation. A deleted ID no longer implies
    // that the analysis database has a corresponding input.
    missing: RwLock<FxHashSet<FileId>>,
    map: RwLock<IndexSet<PathBuf, BuildHasherDefault<FxHasher>>>,
}

impl PathInterner {
    // Share an overlay with the indexed file when a folder was opened through a symlink.
    // Keep paths under Bazel's external tree distinct from local overrides.
    fn editor_path(&self, path: PathBuf, workspace: &Path) -> PathBuf {
        if let Ok(real) = path.canonicalize()
            && real != path
            && real.starts_with(workspace)
            && !workspace.as_os_str().is_empty()
        {
            self.aliases.write().insert(path, real.clone());
            return real;
        }
        path
    }
    pub(crate) fn intern_path(&self, path: PathBuf) -> FileId {
        let index = self.map.write().insert_full(path).0;
        let id = FileId(index as u32);
        self.missing.write().remove(&id);
        id
    }

    pub(crate) fn lookup_by_path_buf(&self, path: &PathBuf) -> Option<FileId> {
        let aliases = self.aliases.read();
        self.map
            .read()
            .get_index_of(aliases.get(path).unwrap_or(path))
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

mod mappings;

pub(crate) use mappings::MappingBatch;
use mappings::NestedWorkspace;

// In-flight readers may finish after a module change or a repository fetch.
// Swapping this cache as a unit keeps those readers from repopulating it with
// stale symlink targets, paths or apparent names.
#[derive(Default)]
struct LoadCache {
    paths: DashMap<(FileId, String), PathBuf>,
    reverse_repo_map: OnceLock<FxHashMap<String, String>>,
    local_repo_roots: OnceLock<Vec<(PathBuf, String)>>,
}

pub(crate) struct DefaultFileLoader {
    bazel_client: Arc<dyn BazelClient>,
    interner: Arc<PathInterner>,
    info: RwLock<LoaderWorkspaceInfo>,
    loads: RwLock<Arc<LoadCache>>,
    mappings: Mutex<mappings::Cache>,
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
            loads: Default::default(),
            mappings: Default::default(),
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
        self.clear_repo_map_cache();
    }

    pub(crate) fn clear_repo_map_cache(&self) {
        self.mappings.lock().invalidate();
        self.clear_load_cache();
    }

    pub(crate) fn clear_load_cache(&self) {
        *self.loads.write() = Arc::default();
    }

    fn local_repo_for_path(&self, path: &Path) -> Option<(PathBuf, String)> {
        let find_match = |roots: &[(PathBuf, String)], candidate: &Path| {
            roots
                .iter()
                .find(|(root, _)| candidate.starts_with(root))
                .cloned()
        };

        let canonical_candidate = path.canonicalize().ok();
        let loads = Arc::clone(&self.loads.read());
        if let Some(roots) = loads.local_repo_roots.get() {
            if let Some(hit) = find_match(roots, path) {
                return Some(hit);
            }
            if let Some(canon) = canonical_candidate.as_deref() {
                return find_match(roots, canon);
            }
            return None;
        }

        let (external_output_base, workspace) = {
            let info = self.info.read();
            (info.external_output_base.clone(), info.workspace.clone())
        };
        let canonical_ext = external_output_base
            .canonicalize()
            .unwrap_or_else(|_| external_output_base.clone());
        let canonical_workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.clone());
        let mut roots = Vec::new();
        if let Ok(entries) = fs::read_dir(&external_output_base) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name == "_main" || name == "__main__" {
                    continue;
                }
                let Ok(target) = entry.path().canonicalize() else {
                    continue;
                };
                if target == canonical_workspace || target == workspace {
                    continue;
                }
                if !target.starts_with(&canonical_ext) && target.is_dir() {
                    roots.push((target, name));
                }
            }
        }
        // Sort longest prefix first so nested local repos inside other local repos match tightly.
        roots.sort_by(|a, b| {
            b.0.components()
                .count()
                .cmp(&a.0.components().count())
                .then_with(|| b.0.as_os_str().len().cmp(&a.0.as_os_str().len()))
        });

        let found = find_match(&roots, path).or_else(|| {
            canonical_candidate
                .as_deref()
                .and_then(|canon| find_match(&roots, canon))
        });
        let _ = loads.local_repo_roots.set(roots);
        found
    }

    fn standalone_nested_root(&self, from_path: &Path) -> Option<PathBuf> {
        let (workspace, external_output_base) = {
            let info = self.info.read();
            (info.workspace.clone(), info.external_output_base.clone())
        };
        if is_inside_dir(from_path, &external_output_base) || !is_inside_dir(from_path, &workspace)
        {
            return None;
        }
        if self.local_repo_for_path(from_path).is_some() {
            return None;
        }
        pesto_bazel::resolve_workspace(from_path)
            .ok()
            .flatten()
            .map(|(root, _)| root)
            .filter(|root| is_strictly_inside_workspace(root, &workspace))
    }

    fn nested_workspace_for_root(&self, root: &Path) -> Option<Arc<NestedWorkspace>> {
        let (outer_workspace, external_output_base) = {
            let info = self.info.read();
            (info.workspace.clone(), info.external_output_base.clone())
        };
        if !is_strictly_inside_workspace(root, &outer_workspace)
            || is_inside_dir(root, &external_output_base)
        {
            return None;
        }
        if self.local_repo_for_path(root).is_some() {
            return None;
        }
        self.nested_workspace(root)
    }

    fn apparent_repo_for_canonical(&self, canonical: &str) -> Option<String> {
        let loads = Arc::clone(&self.loads.read());
        if let Some(map) = loads.reverse_repo_map.get() {
            return map.get(canonical).cloned();
        }
        let mapping = self.repository_mapping("")?;
        let mut reverse = FxHashMap::default();
        for (apparent, canon) in mapping.iter() {
            if !apparent.is_empty() && !canon.is_empty() {
                reverse
                    .entry(canon.clone())
                    .or_insert_with(|| apparent.clone());
            }
        }
        let found = reverse.get(canonical).cloned();
        let _ = loads.reverse_repo_map.set(reverse);
        found
    }

    pub(crate) fn mapping_generation(&self) -> u64 {
        self.mappings.lock().generation
    }

    fn request_fetch(&self, file_id: FileId, repo: String) {
        let cache = self.mappings.lock();
        if cache.local_only() {
            return;
        }
        let _ =
            self.fetch_repo_sender
                .send(Task::FetchExternalRepoRequest(FetchExternalRepoRequest {
                    generation: cache.generation,
                    file_id,
                    repo,
                }));
    }

    fn maybe_fetch_repo_for_label(&self, label: &Label<'_>, from: FileId) {
        if !label.has_leading_slashes() || label.repo().is_empty() {
            return;
        }
        let from_path = self.interner.lookup_by_file_id(from);
        // A partial nested label must never trigger the parent root's mapping
        // or fetch. The fetch queue currently targets only the parent client.
        if self.standalone_nested_root(&from_path).is_some() {
            return;
        }
        let (external_output_base, bzlmod_enabled) = {
            let info = self.info.read();
            (info.external_output_base.clone(), info.bzlmod_enabled)
        };
        let canonical = match label.kind() {
            RepoKind::Canonical => Some(label.repo().to_string()),
            RepoKind::Apparent if bzlmod_enabled => {
                self.repo_for_path(&from_path).and_then(|from_repo| {
                    self.repository_mapping(&from_repo)?
                        .get(label.repo())
                        .cloned()
                })
            }
            RepoKind::Apparent => Some(label.repo().to_string()),
            RepoKind::Current => None,
        };
        if let Some(repo) = canonical
            && !repo.is_empty()
            && !external_output_base
                .join(&repo)
                .try_exists()
                .ok()
                .unwrap_or_default()
        {
            self.request_fetch(from, repo);
        }
    }
}

pub(crate) struct ResolvedLabel {
    pub(crate) root: PathBuf,
    pub(crate) resolved_path: PathBuf,
    // Eligible for a fetch from the main workspace. Standalone nested roots
    // resolve already materialized dependencies using their own output base.
    canonical_repo: Option<String>,
}

impl DefaultFileLoader {
    pub(crate) fn resolve_label(
        &self,
        label: &Label<'_>,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedLabel>> {
        let (workspace, workspace_name, external_output_base, bzlmod_enabled) = {
            let info = self.info.read();
            (
                info.workspace.clone(),
                info.workspace_name.clone(),
                info.external_output_base.clone(),
                info.bzlmod_enabled,
            )
        };
        let from_path = self.interner.lookup_by_file_id(from);
        let standalone_nested_root = self.standalone_nested_root(&from_path);
        let repo_kind = label.kind();
        let mut canonical_repo_res = None;
        let (root, package) = match &repo_kind {
            RepoKind::Apparent | RepoKind::Canonical
                if label.repo().is_empty() && standalone_nested_root.is_some() =>
            {
                (standalone_nested_root.unwrap(), PathBuf::new())
            }
            RepoKind::Apparent | RepoKind::Canonical if standalone_nested_root.is_some() => {
                let nested_root = standalone_nested_root.unwrap();
                let Some(nested) = self.nested_workspace_for_root(&nested_root) else {
                    return Ok(None);
                };
                match &repo_kind {
                    RepoKind::Apparent if nested.bzlmod_enabled => {
                        let canonical_repo = nested.mapping.get(label.repo()).cloned();
                        match canonical_repo {
                            Some(canonical_repo) => (
                                if canonical_repo.is_empty() {
                                    nested.workspace.clone()
                                } else {
                                    nested.external_output_base.join(canonical_repo)
                                },
                                PathBuf::new(),
                            ),
                            None => {
                                bail!(
                                    "Could not resolve repository \"@{}\" from nested workspace repository mapping",
                                    label.repo()
                                )
                            }
                        }
                    }
                    _ => {
                        if nested.workspace_name.as_deref() == Some(label.repo()) {
                            (nested.workspace.clone(), PathBuf::new())
                        } else {
                            (
                                nested.external_output_base.join(label.repo()),
                                PathBuf::new(),
                            )
                        }
                    }
                }
            }
            RepoKind::Apparent if bzlmod_enabled => {
                let Some(from_repo) = self.repo_for_path(&from_path) else {
                    return Ok(None);
                };
                let Some(mapping) = self.repository_mapping(&from_repo) else {
                    return Ok(None);
                };
                let canonical_repo = mapping.get(label.repo()).cloned();
                match canonical_repo {
                    Some(canonical_repo) => (
                        if canonical_repo.is_empty() {
                            workspace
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
                    (workspace, PathBuf::new())
                } else {
                    (external_output_base.join(label.repo()), PathBuf::new())
                }
            }
            RepoKind::Current => {
                // Find the Bazel workspace root.
                match pesto_bazel::resolve_workspace(from_path)? {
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
            root,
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
        let (file_id, contents) = if let Some(file_id) = self.interner.lookup_by_path_buf(&path)
            && !self.interner.missing.read().contains(&file_id)
        {
            (file_id, None)
        } else {
            let contents = match fs::read_to_string(&path) {
                Ok(contents) => contents,
                Err(err) => {
                    if let Some(canonical_repo) = fetch_repo_on_err
                        && !self
                            .info
                            .read()
                            .external_output_base
                            .join(&canonical_repo)
                            .try_exists()
                            .ok()
                            .unwrap_or_default()
                    {
                        self.request_fetch(from, canonical_repo);
                    }
                    return Err(pesto_common::MissingModule::load_error(path, err));
                }
            };

            (self.interner.intern_path(path), Some(contents))
        };

        Ok((file_id, contents))
    }

    fn repo_for_path(&self, path: &Path) -> Option<String> {
        let (external_output_base, workspace) = {
            let info = self.info.read();
            (info.external_output_base.clone(), info.workspace.clone())
        };
        if let Ok(stripped) = path.strip_prefix(&external_output_base) {
            return stripped
                .components()
                .next()
                .as_ref()
                .and_then(|component| component.as_os_str().to_str())
                .map(str::to_string);
        }
        if let Some((_, canonical)) = self.local_repo_for_path(path) {
            return Some(canonical);
        }
        if path.starts_with(&workspace) {
            Some(String::new())
        } else {
            None
        }
    }

    pub(crate) fn repository_for_path(&self, path: &Path, root: Option<&Path>) -> String {
        if let Some(repo) = self.repo_for_path(path).filter(|repo| !repo.is_empty()) {
            return repo;
        }
        let workspace = self.info.read().workspace.clone();
        let root = root.map_or_else(
            || crate::workspace::root_for(path, &workspace),
            Path::to_owned,
        );
        if root == workspace {
            String::new()
        } else {
            crate::convert::url_from_path_buf(&root)
                .map_or_else(|| root.display().to_string(), |u| u.as_str().to_owned())
        }
    }
}

impl FileLoader for DefaultFileLoader {
    fn canonical_repository_id(&self, from_repository: &str, apparent: &str) -> Option<String> {
        self.mappings
            .lock()
            .cached_repository(from_repository, apparent)
    }

    fn repository_id(&self, file_id: FileId) -> String {
        self.repository_for_path(&self.interner.lookup_by_file_id(file_id), None)
    }

    fn resolve_path(&self, path: &str, from: FileId) -> anyhow::Result<Option<ResolvedPath>> {
        // Parse the load path as a Bazel label.
        let label =
            Label::parse(path).map_err(|err| anyhow!("error parsing label: {}", err.err))?;

        let Some(resolved_label) = self.resolve_label(&label, from)? else {
            return Ok(None);
        };
        let maybe_file_path = resolved_label.resolved_path.join(label.target());
        let res = if fs::metadata(&maybe_file_path).is_ok_and(|metadata| metadata.is_file()) {
            ResolvedPath::Source {
                path: maybe_file_path.canonicalize().unwrap_or(maybe_file_path),
            }
        } else {
            if label.target().is_empty() {
                if let Some(canonical_repo) = resolved_label.canonical_repo
                    && !self
                        .info
                        .read()
                        .external_output_base
                        .join(&canonical_repo)
                        .try_exists()
                        .ok()
                        .unwrap_or_default()
                {
                    self.request_fetch(from, canonical_repo);
                }
                return Ok(None);
            }

            let Some(build_file) = find_build_file(&resolved_label.resolved_path) else {
                if let Some(canonical_repo) = resolved_label.canonical_repo
                    && !self
                        .info
                        .read()
                        .external_output_base
                        .join(&canonical_repo)
                        .try_exists()
                        .ok()
                        .unwrap_or_default()
                {
                    self.request_fetch(from, canonical_repo);
                }
                return Ok(None);
            };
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

    fn load_file(&self, path: &str, from: FileId) -> anyhow::Result<Option<LoadFileResult>> {
        // Parse the load path as a Bazel label.
        let label = match Label::parse(path) {
            Ok(label) => label,
            Err(err) => {
                self.maybe_fetch_repo_for_label(&err.partial, from);
                return Err(anyhow!("error parsing label: {}", err.err));
            }
        };

        // Only .bzl and .scl files can be loaded.
        let is_scl = is_scl_file(label.target());
        if !is_starlark_load_file(label.target()) {
            self.maybe_fetch_repo_for_label(&label, from);
            bail!("cannot load a non-bzl file");
        }

        let loads = Arc::clone(&self.loads.read());
        let key = (from, path.to_owned());
        let cached_path = loads.paths.get(&key).map(|p| p.clone());
        let (uncanon_path, canonical_repo, from_cache) = if let Some(path) = cached_path {
            (path, None, true)
        } else {
            let Some(res) = self.resolve_label(&label, from)? else {
                return Ok(None);
            };
            let resolved_path = res.resolved_path.join(label.target());
            (resolved_path, res.canonical_repo, false)
        };

        // Compute `is_external` before canonicalizing so vendored external repos keep
        // their external classification even when symlinks resolve into the workspace.
        let is_external = !uncanon_path.starts_with(&self.info.read().workspace);
        // Preserve the identity of an existing editor overlay, including when
        // a workspace path is a symlink (e.g. /var on macOS).
        let resolved_path = if self.interner.lookup_by_path_buf(&uncanon_path).is_some() {
            uncanon_path.clone()
        } else {
            uncanon_path
                .canonicalize()
                .unwrap_or_else(|_| uncanon_path.clone())
        };
        let api_context = if is_scl {
            APIContext::Scl
        } else {
            APIContext::Bzl
        };
        let info = FileInfo {
            api_context,
            is_external,
        };

        let (file_id, contents) = self.maybe_intern_file(resolved_path, from, canonical_repo)?;
        if !from_cache {
            loads.paths.insert(key, uncanon_path);
        }
        Ok(Some(LoadFileResult {
            file_id,
            info,
            contents,
        }))
    }

    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        let from_path = self.interner.lookup_by_file_id(from);
        // Determine the loading file's workspace root and package.
        let Some((mut root, package)) = pesto_bazel::resolve_workspace(&from_path)? else {
            return Ok(None);
        };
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

        let standalone_nested_root = self.standalone_nested_root(&from_path);

        if !label.has_leading_slashes()
            && !label.is_relative()
            && err != Some(ParseError::InvalidRepo)
        {
            return Ok(match label.kind() {
                RepoKind::Apparent if standalone_nested_root.is_some() => {
                    let nested_root = standalone_nested_root.unwrap();
                    let Some(nested) = self.nested_workspace_for_root(&nested_root) else {
                        return Ok(None);
                    };
                    if nested.bzlmod_enabled {
                        Some(
                            nested
                                .mapping
                                .keys()
                                .cloned()
                                .map(|repo| LoadItemCandidate {
                                    kind: LoadItemCandidateKind::Directory,
                                    path: repo,
                                    replace_trailing_slash: false,
                                })
                                .collect(),
                        )
                    } else {
                        None
                    }
                }
                RepoKind::Apparent if bzlmod_enabled => {
                    let from_repo = self.repo_for_path(&from_path).unwrap_or_default();
                    self.repository_mapping(&from_repo).map(|mapping| {
                        mapping
                            .keys()
                            .cloned()
                            .map(|repo| LoadItemCandidate {
                                kind: LoadItemCandidateKind::Directory,
                                path: repo,
                                replace_trailing_slash: false,
                            })
                            .collect()
                    })
                }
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
                RepoKind::Current => None,
            });
        }

        let mut canonical_repo_for_fetch = None;
        match label.kind() {
            RepoKind::Apparent | RepoKind::Canonical
                if label.repo().is_empty() && standalone_nested_root.is_some() =>
            {
                root = standalone_nested_root.unwrap();
            }
            RepoKind::Apparent | RepoKind::Canonical if standalone_nested_root.is_some() => {
                let nested_root = standalone_nested_root.unwrap();
                let Some(nested) = self.nested_workspace_for_root(&nested_root) else {
                    return Ok(None);
                };
                match label.kind() {
                    RepoKind::Apparent if nested.bzlmod_enabled => {
                        let Some(canonical_repo) = nested.mapping.get(label.repo()).cloned() else {
                            return Ok(None);
                        };
                        root = if canonical_repo.is_empty() {
                            nested.workspace.clone()
                        } else {
                            nested.external_output_base.join(canonical_repo)
                        };
                    }
                    _ => {
                        root = if nested.workspace_name.as_deref() == Some(label.repo()) {
                            nested.workspace.clone()
                        } else {
                            nested.external_output_base.join(label.repo())
                        };
                    }
                }
            }
            RepoKind::Apparent if bzlmod_enabled => {
                let Some(from_repo) = self.repo_for_path(&from_path) else {
                    return Ok(None);
                };
                let Some(canonical_repo) = self
                    .repository_mapping(&from_repo)
                    .and_then(|mapping| mapping.get(label.repo()).cloned())
                else {
                    return Ok(None);
                };
                root = if canonical_repo.is_empty() {
                    workspace
                } else {
                    canonical_repo_for_fetch = Some(canonical_repo.clone());
                    external_output_base.join(canonical_repo)
                };
            }
            RepoKind::Canonical | RepoKind::Apparent => {
                root = if workspace_name.as_deref() == Some(label.repo()) || label.repo().is_empty()
                {
                    workspace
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
                    let Some((target_dir, _)) = strip_slashes_or_pop_dir(label.target()) else {
                        return Ok(None);
                    };
                    read_dir_targets(package_dir.join(target_dir)).map(Some)
                } else {
                    // Otherwise, find package candidates.
                    let Some((package_dir, has_trailing_slash)) =
                        strip_slashes_or_pop_dir(label.package())
                    else {
                        return Ok(None);
                    };
                    read_dir_packages_and_targets(root.join(package_dir), has_trailing_slash)
                        .map(Some)
                }
            }

            _ => {
                // Don't offer completions for any other parsing errors.
                Ok(None)
            }
        };
        if res.is_err()
            && let Some(repo) = canonical_repo_for_fetch
            && !root.try_exists().ok().unwrap_or_default()
        {
            self.request_fetch(from, repo);
        }
        res
    }

    fn resolve_build_file(&self, file_id: FileId) -> Option<String> {
        let path = self.interner.lookup_by_file_id(file_id);
        let workspace = self.info.read().workspace.clone();
        let rel = if let Ok(Some((ws_root, _))) = pesto_bazel::resolve_workspace(&path) {
            path.strip_prefix(&ws_root).ok()?.to_path_buf()
        } else {
            path.strip_prefix(&workspace).ok()?.to_path_buf()
        };
        if pesto_bazel::is_build_file_name(&rel.file_name()?.to_string_lossy()) {
            Some(rel.parent()?.to_string_lossy().replace(MAIN_SEPARATOR, "/"))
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
        if let Some((repo_root, canonical)) = self.local_repo_for_path(&path) {
            let canon_path = path.canonicalize().unwrap_or_else(|_| path.clone());
            let rel = canon_path
                .strip_prefix(&repo_root)
                .or_else(|_| path.strip_prefix(&repo_root))
                .ok()?;
            let file_name = rel.file_name()?.to_str()?;
            let dir = rel
                .parent()
                .map_or_default(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"));
            return Some(match self.apparent_repo_for_canonical(&canonical) {
                Some(apparent) => format!("@{apparent}//{dir}:{file_name}"),
                None => format!("@@{canonical}//{dir}:{file_name}"),
            });
        }
        if !is_inside_dir(&path, &external_output_base)
            && let Ok(Some((ws_root, _))) = pesto_bazel::resolve_workspace(&path)
            && is_strictly_inside_workspace(&ws_root, &workspace)
        {
            let rel = path.strip_prefix(&ws_root).ok()?;
            let file_name = rel.file_name()?.to_str()?;
            let dir = rel
                .parent()
                .map_or_default(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"));
            return Some(format!("//{dir}:{file_name}"));
        }
        if let Ok(rel) = path.strip_prefix(&workspace) {
            let file_name = rel.file_name()?.to_str()?;
            let dir = rel
                .parent()
                .map_or_default(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"));
            return Some(format!("//{dir}:{file_name}"));
        }
        if let Ok(stripped) = path.strip_prefix(&external_output_base) {
            let mut components = stripped.components();
            let canonical = components.next()?.as_os_str().to_str()?;
            let rel = components.as_path();
            let file_name = rel.file_name()?.to_str()?;
            let dir = rel
                .parent()
                .map_or_default(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"));
            return Some(match self.apparent_repo_for_canonical(canonical) {
                Some(apparent) => format!("@{apparent}//{dir}:{file_name}"),
                None => format!("@@{canonical}//{dir}:{file_name}"),
            });
        }
        let (ws_root, _) = pesto_bazel::resolve_workspace(&path).ok()??;
        let rel = path.strip_prefix(&ws_root).ok()?;
        let file_name = rel.file_name()?.to_str()?;
        let dir = rel
            .parent()
            .map_or_default(|p| p.to_string_lossy().replace(MAIN_SEPARATOR, "/"));
        Some(format!("//{dir}:{file_name}"))
    }

    fn resolve_package_dir(&self, file_id: FileId) -> Option<PathBuf> {
        self.interner
            .lookup_by_file_id(file_id)
            .parent()
            .map(Path::to_path_buf)
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        Some(self.info.read().workspace.clone())
    }

    fn file_path(&self, file_id: FileId) -> Option<PathBuf> {
        Some(self.interner.lookup_by_file_id(file_id))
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
                } else if is_starlark_load_file(file_name) {
                    (
                        LoadItemCandidateKind::File,
                        format!(":{file_name}"),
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
                    } else if is_starlark_load_file(file_name) {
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

pub(crate) fn find_build_file(path: impl AsRef<Path>) -> Option<String> {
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
        file_name if pesto_bazel::is_build_file_name(file_name) => Some(2),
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
                api_context_for_workspace_path(workspace, path),
                Some(APIContext::Build),
                "{path}",
            );
        }
        assert_eq!(
            api_context_for_workspace_path(workspace, "/workspace/pkg/BUILDING"),
            None,
        );
        assert_eq!(
            api_context_for_workspace_path(workspace, "/workspace/pkg/foo.star"),
            None,
        );
    }

    #[test]
    fn bazelrc_and_bazeliskrc_contexts() {
        let workspace = Path::new("/workspace");
        for path in [
            "/workspace/.bazelrc",
            "/workspace/tools/ci.bazelrc",
            "/workspace/.bazelrc.user",
        ] {
            assert_eq!(
                api_context_for_workspace_path(workspace, path),
                Some(APIContext::Bazelrc),
                "{path}"
            );
        }
        for path in ["/workspace/.bazeliskrc", "/workspace/ci.bazeliskrc"] {
            assert_eq!(
                api_context_for_workspace_path(workspace, path),
                Some(APIContext::Bazeliskrc),
                "{path}"
            );
        }
    }

    struct NestedMockBazelClient;

    impl BazelClient for NestedMockBazelClient {
        fn build_language(&self) -> anyhow::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn info(&self) -> anyhow::Result<pesto_bazel::client::BazelInfo> {
            Ok(pesto_bazel::client::BazelInfo::default())
        }

        fn resolve_repo_from_mapping(
            &self,
            apparent_repo: &str,
            from_repo: &str,
        ) -> anyhow::Result<Option<String>> {
            Ok(match (from_repo, apparent_repo) {
                ("", "sub") => Some("sub+".to_string()),
                ("sub+", "dep") => Some("dep_for_sub+".to_string()),
                ("", "dep") => Some("dep_for_root+".to_string()),
                _ => None,
            })
        }

        fn clear_repo_mappings(&self) {}

        fn null_query_external_repo_targets(&self, _repo: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
            Ok(match from_repo {
                "" => vec!["sub".to_string(), "dep".to_string()],
                "sub+" => vec!["sub_only_dep".to_string(), "dep".to_string()],
                _ => Vec::new(),
            })
        }

        fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn fetch_repo(&self, _repo: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn dump_repo_mapping(&self, repo: &str) -> anyhow::Result<HashMap<String, String>> {
            let mut map = HashMap::new();
            match repo {
                "" => {
                    map.insert("sub".to_string(), "sub+".to_string());
                    map.insert("dep".to_string(), "dep_for_root+".to_string());
                }
                "sub+" => {
                    map.insert("dep".to_string(), "dep_for_sub+".to_string());
                    map.insert("sub_only_dep".to_string(), "sub_only_dep+".to_string());
                }
                _ => {}
            }
            Ok(map)
        }

        fn mod_graph(&self) -> anyhow::Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    fn make_temp_dir(name: &str) -> PathBuf {
        let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("pesto_doc_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // Keep the event loop stopped so no background mapping result can race
    // these assertions. A real request handler only has access to the loader.
    fn offline_server(base: &Path, client: Arc<dyn BazelClient>) -> crate::server::Server {
        let workspace = base.join("ws");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("MODULE.bazel"), "").unwrap();
        let config = crate::config::ServerConfig {
            bcr_network: false,
            workspace_indexing: false,
            bcr_cache_dir: Some(base.join("bcr")),
            ..Default::default()
        };
        let (_client, connection) = lsp_server::Connection::memory();
        let server = crate::server::Server::new_with_bazel_context(
            connection,
            config,
            client,
            crate::bazel::BazelContext {
                info: pesto_bazel::client::BazelInfo {
                    workspace: workspace.clone(),
                    output_base: base.join("out"),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        // Simulate a newly configured Bzlmod workspace without startup prefetch.
        server
            .loader
            .update_workspace_info(workspace, None, base.join("out/external"), true);
        server
    }

    fn interning_fixture(name: &str) -> (PathBuf, crate::server::Server, FileId) {
        let base = make_temp_dir(name).canonicalize().unwrap();
        let mut server = offline_server(&base, Arc::new(NestedMockBazelClient));
        fs::create_dir_all(base.join("ws/pkg")).unwrap();
        let main = base.join("ws/BUILD.bazel");
        server.document_manager.write().open(
            main.clone(),
            1,
            "load('//pkg:defs.bzl', 'value')\nfilegroup(name = value, srcs = ['//pkg:dep'])\n"
                .into(),
        );
        server.process_changes().unwrap();
        let id = server.loader.interner.lookup_by_path_buf(&main).unwrap();
        (base, server, id)
    }

    #[test]
    fn unrelated_edit_does_not_repeat_a_missing_repository_fetch() {
        let (base, mut server, main) = interning_fixture("missing_repository");
        let sibling = base.join("ws/pkg/edit.bzl");
        {
            let mut docs = server.document_manager.write();
            docs.modify(
                main,
                "load('@@absent//:defs.bzl', 'value')\nout = value\n".into(),
                2,
            );
            docs.open(sibling.clone(), 1, "x = 0\n".into());
        }
        server.process_changes().unwrap();
        let edited = server.loader.interner.lookup_by_path_buf(&sibling).unwrap();
        let fetches = |server: &crate::server::Server| {
            server
                .task_pool_handle
                .receiver
                .try_iter()
                .filter(|t| matches!(t, Task::FetchExternalRepoRequest(_)))
                .count()
        };
        let expected = server.analysis.snapshot().diagnostics(main).unwrap();
        assert_eq!(fetches(&server), 1);
        server
            .document_manager
            .write()
            .modify(edited, "x = 1\n".into(), 2);
        server.process_changes().unwrap();
        assert_eq!(
            server.analysis.snapshot().diagnostics(main).unwrap(),
            expected
        );
        assert_eq!(fetches(&server), 0);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn recovering_a_missing_module_keeps_unrelated_files_warm() {
        let (base, mut server, main) = interning_fixture("recover_selective");
        let other = base.join("ws/pkg/other.bzl");
        let edit = base.join("ws/pkg/edit.bzl");
        {
            let mut docs = server.document_manager.write();
            docs.open(other.clone(), 1, "other = 5\n".into());
            docs.open(edit.clone(), 1, "x = 0\n".into());
        }
        server.process_changes().unwrap();
        let unrelated = server.loader.interner.lookup_by_path_buf(&other).unwrap();
        let edited = server.loader.interner.lookup_by_path_buf(&edit).unwrap();
        let missing = |server: &crate::server::Server| {
            server
                .analysis
                .snapshot()
                .diagnostics(main)
                .unwrap()
                .iter()
                .any(|d| d.message.contains("Could not resolve module"))
        };
        assert!(missing(&server));
        server.analysis.snapshot().diagnostics(unrelated).unwrap();
        fs::write(base.join("ws/pkg/defs.bzl"), "value = 'now present'\n").unwrap();
        server
            .document_manager
            .write()
            .modify(edited, "x = 1\n".into(), 2);
        server.process_changes().unwrap();
        server.analysis.snapshot().diagnostics(unrelated).unwrap();
        assert!(!missing(&server));
        let stats = server.analysis.inference_stats();
        assert!(stats.contains("file_hits=1 file_misses=3 "), "{stats}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn missing_disk_import_is_reused_until_the_file_appears() {
        let (base, mut server, main) = interning_fixture("recover_missing");
        let sibling = base.join("ws/pkg/edit.bzl");
        server
            .document_manager
            .write()
            .open(sibling.clone(), 1, "x = 0\n".into());
        server.process_changes().unwrap();
        let edited = server.loader.interner.lookup_by_path_buf(&sibling).unwrap();
        let missing = |server: &crate::server::Server| {
            server
                .analysis
                .snapshot()
                .diagnostics(main)
                .unwrap()
                .iter()
                .any(|d| d.message.contains("Could not resolve module"))
        };
        assert!(missing(&server));
        server
            .document_manager
            .write()
            .modify(edited, "x = 1\n".into(), 2);
        server.process_changes().unwrap();
        assert!(missing(&server));
        let stats = server.analysis.inference_stats();
        assert!(stats.contains("file_hits=1 file_misses=1 "), "{stats}");
        // No watcher notification. A generated module can appear between edits.
        fs::write(base.join("ws/pkg/defs.bzl"), "value = 'now present'\n").unwrap();
        server
            .document_manager
            .write()
            .modify(edited, "x = 2\n".into(), 3);
        server.process_changes().unwrap();
        assert!(!missing(&server));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn interned_module_is_read_before_database_publication() {
        let (base, mut server, main) = interning_fixture("interned_module");
        let path = base.join("ws/pkg/defs.bzl");
        let text = "value = 'disk'\n";
        fs::write(&path, text).unwrap();
        // Pause the first load after the ID is visible but before it reaches Salsa.
        let first = server
            .loader
            .load_file("//pkg:defs.bzl", main)
            .unwrap()
            .unwrap();
        assert_eq!(first.contents.as_deref(), Some(text));
        let snapshot = server.analysis.snapshot();
        snapshot.diagnostics(main).unwrap();
        assert_eq!(snapshot.file_contents(first.file_id).unwrap(), Some(text));
        drop(snapshot);

        // Once published, an open buffer wins even when disk contents differ.
        let draft = "value = 'draft'\n";
        server.document_manager.write().open(path, 1, draft.into());
        server.process_changes().unwrap();
        let snapshot = server.analysis.snapshot();
        snapshot.diagnostics(main).unwrap();
        assert_eq!(snapshot.file_contents(first.file_id).unwrap(), Some(draft));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn interned_build_is_read_before_database_publication() {
        let (base, server, main) = interning_fixture("interned_build");
        let text = "filegroup(name = 'dep')\n";
        fs::write(base.join("ws/pkg/BUILD.bazel"), text).unwrap();
        let Some(ResolvedPath::BuildTarget {
            build_file,
            contents,
            ..
        }) = server.loader.resolve_path("//pkg:dep", main).unwrap()
        else {
            panic!("expected target in pkg")
        };
        assert_eq!(contents.as_deref(), Some(text));
        let snapshot = server.analysis.snapshot();
        let links = snapshot.document_links(main).unwrap().unwrap();
        assert_eq!(snapshot.file_contents(build_file).unwrap(), Some(text));
        assert!(
            links
                .iter()
                .any(|link| link.tooltip.as_deref() == Some("//pkg:dep"))
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn interned_module_read_failure_does_not_publish_an_empty_input() {
        let (base, mut server, main) = interning_fixture("interned_missing");
        let path = base.join("ws/pkg/defs.bzl");
        let id = server.loader.interner.intern_path(path.clone());
        let snapshot = server.analysis.snapshot();
        snapshot.diagnostics(main).unwrap();
        assert!(snapshot.file_contents(id).unwrap().is_none());
        drop(snapshot);

        let text = "value = 'recovered'\n";
        fs::write(path, text).unwrap();
        server.analysis.invalidate_type_inference();
        let snapshot = server.analysis.snapshot();
        snapshot.diagnostics(main).unwrap();
        assert_eq!(snapshot.file_contents(id).unwrap(), Some(text));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn editor_mapping_misses_are_deferred_and_coalesced() {
        let base = make_temp_dir("deferred_mapping");
        let dep = base.join("out/external/dep_for_root+/x");
        fs::create_dir_all(&dep).unwrap();
        fs::write(dep.join("y.bzl"), "Y = 3\n").unwrap();
        let server = offline_server(&base, Arc::new(NestedMockBazelClient));
        let loader = &server.loader;
        let build = base.join("ws/BUILD.bazel");
        fs::write(&build, "").unwrap();
        let from = loader.interner.intern_path(build);
        for _ in 0..10 {
            assert!(loader.load_file("@dep//x:y.bzl", from).unwrap().is_none());
            assert!(
                loader
                    .resolve_path("@dep//x:y.bzl", from)
                    .unwrap()
                    .is_none()
            );
            assert!(
                loader
                    .apparent_repo_for_canonical("dep_for_root+")
                    .is_none()
            );
        }
        let events = &server.task_pool_handle.receiver;
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        let old_job = loader.take_mapping_job().unwrap();
        assert!(loader.load_file("@dep//x:y.bzl", from).unwrap().is_none());
        assert!(events.is_empty(), "in-flight request was duplicated");

        // A new module configuration can reuse the same repository name.
        loader.clear_repo_map_cache();
        loader.request_root_mapping();
        assert!(events.is_empty());
        assert!(!loader.apply_mappings(old_job.run()));
        assert!(
            loader
                .apparent_repo_for_canonical("dep_for_root+")
                .is_none()
        );
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        let new_job = loader.take_mapping_job().unwrap();
        assert!(loader.apply_mappings(new_job.run()));
        let loaded = loader.load_file("@dep//x:y.bzl", from).unwrap().unwrap();
        assert_eq!(loaded.contents.as_deref(), Some("Y = 3\n"));
        assert_eq!(
            loader
                .apparent_repo_for_canonical("dep_for_root+")
                .as_deref(),
            Some("dep")
        );
        assert!(
            loader
                .list_load_candidates("@d", from)
                .unwrap()
                .unwrap()
                .iter()
                .any(|c| c.path == "dep")
        );
        assert!(events.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prefetching_direct_dependencies_avoids_cascading_invalidations() {
        let base = make_temp_dir("prefetch_mapping");
        let server = offline_server(&base, Arc::new(NestedMockBazelClient));
        let loader = &server.loader;
        let events = &server.task_pool_handle.receiver;
        loader.request_root_mapping();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        loader.prefetch_direct_dependencies();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        // No importer has asked for these mappings yet. Completing the warmup
        // must not cancel a hover or restart all diagnostics.
        assert!(!loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert_eq!(
            loader.repository_mapping("sub+").unwrap()["dep"],
            "dep_for_sub+"
        );
        assert!(events.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn editor_mapping_retry_preserves_successes_and_only_requeues_demanded_misses() {
        use std::os::unix::fs::PermissionsExt;

        let base = make_temp_dir("retry_mapping");
        let tool = base.join("fake-bazel");
        fs::write(
            &tool,
            r#"#!/bin/sh
echo "$*" >> "$0.calls"
test "$#" = 3 || exit 1
case "$3" in
    '') echo '{"wanted":"wanted+","unused":"unused+","empty":"empty+"}' ;;
    'empty+') echo '{}' ;;
    *) test -f "$0.online" || exit 1
       echo '{"dep":"available+"}' ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let server = offline_server(&base, Arc::new(pesto_bazel::client::BazelCLI::new(tool)));
        let loader = &server.loader;
        let events = &server.task_pool_handle.receiver;
        loader.request_root_mapping();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        loader.prefetch_direct_dependencies();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(!loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert!(events.is_empty(), "speculative misses stay quiet");
        assert!(!loader.has_mapping_failures());
        assert!(loader.repository_mapping("empty+").unwrap().is_empty());
        assert!(events.is_empty(), "a valid empty mapping is a success");
        loader.repository_mapping("wanted+");
        assert!(
            matches!(events.try_recv(), Ok(Task::MappingFailed(generation))
            if generation == loader.mapping_generation())
        );
        assert!(loader.has_mapping_failures());
        loader.repository_mapping("wanted+");
        assert!(events.is_empty(), "do not retry on every request");
        fs::write(base.join("fake-bazel.online"), "").unwrap();
        fs::write(base.join("fake-bazel.calls"), "").unwrap();
        loader.retry_failed_mappings();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert!(!loader.has_mapping_failures());
        assert_eq!(
            loader.repository_mapping("wanted+").unwrap()["dep"],
            "available+"
        );
        assert!(loader.repository_mapping("empty+").unwrap().is_empty());
        assert!(loader.repository_mapping("").is_some());
        assert!(events.is_empty());
        assert_eq!(
            fs::read_to_string(base.join("fake-bazel.calls")).unwrap(),
            "mod dump_repo_mapping wanted+\n"
        );
        // A previously failed speculative entry can now be read on demand.
        assert!(loader.repository_mapping("unused+").is_none());
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert_eq!(
            loader.repository_mapping("unused+").unwrap()["dep"],
            "available+"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn editor_mapping_queue_limits_outstanding_work_and_retries_after_drain() {
        let base = make_temp_dir("bounded_mappings");
        let server = offline_server(&base, Arc::new(NestedMockBazelClient));
        let loader = &server.loader;
        let events = &server.task_pool_handle.receiver;
        for n in 0..mappings::MAX_OUTSTANDING {
            assert!(loader.repository_mapping(&format!("dep_{n}")).is_none());
        }
        loader.request_root_mapping();
        let mut batches = 0;
        while matches!(events.try_recv(), Ok(Task::MappingRequested)) {
            assert!(events.is_empty());
            assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
            batches += 1;
        }
        assert_eq!(
            batches,
            mappings::MAX_OUTSTANDING.div_ceil(mappings::BATCH_SIZE)
        );
        // A subsequent analysis must be able to retry a miss at capacity.
        loader.request_root_mapping();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert!(loader.repository_mapping("").is_some());
        assert!(events.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn local_only_never_queues_mappings_or_repository_fetches() {
        let base = make_temp_dir("local_only_mapping");
        let server = offline_server(&base, Arc::new(NestedMockBazelClient));
        let loader = &server.loader;
        loader.request_root_mapping();
        assert!(matches!(
            server.task_pool_handle.receiver.try_recv(),
            Ok(Task::MappingRequested)
        ));
        let pending = loader.take_mapping_job().unwrap();
        loader.enable_background_mappings(true);
        assert!(!loader.apply_mappings(pending.run()));
        let build = base.join("ws/BUILD.bazel");
        fs::write(&build, "").unwrap();
        let from = loader.interner.intern_path(build);
        loader.request_root_mapping();
        assert!(loader.nested_workspace(&base.join("ws/nested")).is_none());
        assert!(loader.load_file("@dep//x:y.bzl", from).unwrap().is_none());
        assert!(loader.load_file("@@missing+//x:y.bzl", from).is_err());
        assert!(server.task_pool_handle.receiver.is_empty());
        assert!(loader.take_mapping_job().is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn editor_mapping_misses_never_run_nested_bazel_on_the_request_thread() {
        use std::os::unix::fs::PermissionsExt;

        let base = make_temp_dir("deferred_nested_mapping");
        let tool = base.join("fake-bazel");
        fs::write(
            &tool,
            r#"#!/bin/sh
if [ ! -f invoked ]; then
    touch invoked
    exit 1
fi
case "$1" in
    info)
        echo "output_base: $PWD/out"
        echo "release: release 9.0.0"
        echo "starlark-semantics: default"
        echo "workspace: $PWD"
        ;;
    mod)
        if [ ! -f mapped ]; then touch mapped; exit 1; fi
        echo '{"dep":"nested_dep+"}' ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let server = offline_server(&base, Arc::new(pesto_bazel::client::BazelCLI::new(tool)));
        let loader = &server.loader;
        let nested = base.join("ws/nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("MODULE.bazel"), "").unwrap();
        fs::write(nested.join("BUILD"), "").unwrap();
        fs::write(nested.join("defs.bzl"), "X = 1\n").unwrap();
        let from = loader.interner.intern_path(nested.join("BUILD"));
        assert!(loader.load_file("//:defs.bzl", from).unwrap().is_some());
        assert!(loader.load_file("@dep//:defs.bzl", from).unwrap().is_none());
        assert!(!nested.join("invoked").exists());
        let events = &server.task_pool_handle.receiver;
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        let job = loader.take_mapping_job().unwrap();
        assert!(loader.apply_mappings(job.run()));
        assert!(nested.join("invoked").exists());
        assert!(loader.load_file("@dep//:defs.bzl", from).unwrap().is_none());
        assert!(
            events.is_empty(),
            "failed lookup must not trigger a retry loop"
        );

        // A module change retries the info failure. The first mapping fails
        // separately and should be recoverable without another file change.
        assert!(loader.has_mapping_failures());
        let dep = nested.join("out/external/nested_dep+");
        fs::create_dir_all(&dep).unwrap();
        fs::write(dep.join("defs.bzl"), "X = 2\n").unwrap();
        loader.clear_repo_map_cache();
        assert!(!loader.has_mapping_failures());
        assert!(loader.load_file("@dep//:defs.bzl", from).unwrap().is_none());
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert!(loader.has_mapping_failures());
        loader.retry_failed_mappings();
        assert!(matches!(events.try_recv(), Ok(Task::MappingRequested)));
        assert!(loader.apply_mappings(loader.take_mapping_job().unwrap().run()));
        assert!(!loader.has_mapping_failures());
        let loaded = loader.load_file("@dep//:defs.bzl", from).unwrap().unwrap();
        assert_eq!(loaded.contents.as_deref(), Some("X = 2\n"));
        assert!(loader.load_file("@dep//:defs", from).is_err());
        assert!(loader.load_file("@@missing+//:defs.bzl", from).is_err());
        assert!(
            events.is_empty(),
            "nested misses must not probe or fetch through the parent workspace"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn nested_repo_document_manager_and_local_path_override() {
        let base = make_temp_dir("nested_local");
        let workspace = base.join("ws");
        let subrepo = workspace.join("subrepo");
        let sub_pkg = subrepo.join("pkg");
        let ext = base.join("output_base/external");
        let dep_for_sub = ext.join("dep_for_sub+/x");

        fs::create_dir_all(&sub_pkg).unwrap();
        fs::create_dir_all(&dep_for_sub).unwrap();
        fs::write(workspace.join("MODULE.bazel"), "module(name = \"root\")\n").unwrap();
        fs::write(subrepo.join("MODULE.bazel"), "module(name = \"sub\")\n").unwrap();
        fs::write(sub_pkg.join("foo.bzl"), "FOO = 1\n").unwrap();
        fs::write(sub_pkg.join("bar.bzl"), "BAR = 2\n").unwrap();
        fs::write(sub_pkg.join("BUILD.bazel"), "").unwrap();
        fs::write(dep_for_sub.join("y.bzl"), "Y = 3\n").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&subrepo, ext.join("sub+")).unwrap();

        let interner = Arc::new(PathInterner::default());
        let mut dm = DocumentManager::new(Arc::clone(&interner), workspace.clone(), ext.clone());
        let foo_path = sub_pkg.join("foo.bzl");
        let (ws_root, is_external) = dm.workspace_for_path(&foo_path);
        assert_eq!(ws_root, subrepo);
        assert!(!is_external);
        assert_eq!(
            dm.label_for_path(&foo_path),
            Some("//pkg:foo.bzl".to_string())
        );

        dm.open(foo_path.clone(), 1, "FOO = 1\n".to_string());
        let foo_id = dm.lookup_by_path_buf(&foo_path).unwrap();
        let build_path = sub_pkg.join("BUILD.bazel");
        let build_id = interner.intern_path(build_path);

        let (tx, _rx) = crossbeam_channel::unbounded();
        let loader = DefaultFileLoader::new(
            Arc::new(NestedMockBazelClient),
            interner,
            workspace,
            None,
            ext,
            tx,
            true,
        );

        #[cfg(unix)]
        {
            assert_eq!(loader.repo_for_path(&foo_path), Some("sub+".to_string()));
            let loaded_dep = loader
                .load_file("@dep//x:y.bzl", foo_id)
                .unwrap()
                .expect("expected @dep//x:y.bzl to resolve via sub+ repo mapping");
            assert_eq!(loaded_dep.contents.as_deref(), Some("Y = 3\n"));
            assert_eq!(
                loader.resolve_file_label(foo_id),
                Some("@sub//pkg:foo.bzl".to_string())
            );
            let candidates = loader
                .list_load_candidates("@", foo_id)
                .unwrap()
                .expect("expected repo candidates for sub+");
            assert!(candidates.iter().any(|c| c.path == "sub_only_dep"));
        }

        let loaded_local = loader
            .load_file("//pkg:bar.bzl", foo_id)
            .unwrap()
            .expect("expected //pkg:bar.bzl to resolve inside subrepo");
        assert_eq!(loaded_local.contents.as_deref(), Some("BAR = 2\n"));
        assert_eq!(loader.resolve_build_file(build_id), Some("pkg".to_string()));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn standalone_nested_local_repository() {
        let base = make_temp_dir("nested_standalone");
        let workspace = base.join("ws");
        let nested = workspace.join("nested");
        let pkg = nested.join("pkg");
        let ext = base.join("output_base/external");

        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::write(workspace.join("MODULE.bazel"), "module(name = \"root\")\n").unwrap();
        fs::write(nested.join("MODULE.bazel"), "module(name = \"nested\")\n").unwrap();
        fs::write(pkg.join("a.bzl"), "A = 1\n").unwrap();
        fs::write(pkg.join("b.bzl"), "B = 2\n").unwrap();
        fs::write(pkg.join("BUILD.bazel"), "").unwrap();

        let interner = Arc::new(PathInterner::default());
        let a_path = pkg.join("a.bzl");
        let b_path = pkg.join("b.bzl");
        let a_id = interner.intern_path(a_path);
        let build_id = interner.intern_path(pkg.join("BUILD.bazel"));

        let (tx, _rx) = crossbeam_channel::unbounded();
        let loader = DefaultFileLoader::new(
            Arc::new(NestedMockBazelClient),
            interner,
            workspace,
            None,
            ext,
            tx,
            true,
        );

        let loaded_rel = loader
            .load_file(":b.bzl", a_id)
            .unwrap()
            .expect("expected :b.bzl to resolve inside nested repo");
        assert_eq!(loaded_rel.contents.as_deref(), Some("B = 2\n"));

        let loaded_abs = loader
            .load_file("//pkg:b.bzl", a_id)
            .unwrap()
            .expect("expected //pkg:b.bzl to resolve inside nested repo");
        assert_eq!(loaded_abs.file_id, loaded_rel.file_id);

        let loaded_at = loader
            .load_file("@//pkg:b.bzl", a_id)
            .unwrap()
            .expect("expected @//pkg:b.bzl to resolve inside nested repo");
        assert_eq!(loaded_at.file_id, loaded_rel.file_id);
        assert_eq!(loader.resolve_build_file(build_id), Some("pkg".to_string()));
        assert_eq!(
            loader.resolve_file_label(loaded_abs.file_id),
            Some("//pkg:b.bzl".to_string())
        );
        assert!(b_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn bazel9_main_symlink_does_not_shadow_root_repo() {
        let base = make_temp_dir("bazel9_main_symlink");
        let workspace = base.join("ws");
        let pkg = workspace.join("xtask");
        let ext = base.join("output_base/external");
        let dep = ext.join("dep_for_root+/x");

        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&dep).unwrap();
        fs::write(workspace.join("MODULE.bazel"), "module(name = \"root\")\n").unwrap();
        let build_path = pkg.join("BUILD.bazel");
        fs::write(&build_path, "").unwrap();
        fs::write(dep.join("y.bzl"), "Y = 1\n").unwrap();

        std::os::unix::fs::symlink(&workspace, ext.join("_main")).unwrap();

        let interner = Arc::new(PathInterner::default());
        let build_id = interner.intern_path(build_path.clone());
        let (tx, _rx) = crossbeam_channel::unbounded();
        let loader = DefaultFileLoader::new(
            Arc::new(NestedMockBazelClient),
            interner,
            workspace,
            None,
            ext,
            tx,
            true,
        );

        assert_eq!(loader.repo_for_path(&build_path), Some(String::new()));
        let loaded = loader
            .load_file("@dep//x:y.bzl", build_id)
            .unwrap()
            .expect("expected @dep//x:y.bzl to resolve via root repo mapping");
        assert_eq!(loaded.contents.as_deref(), Some("Y = 1\n"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn external_repos_never_trigger_standalone_nested_workspace() {
        let base = make_temp_dir("external_no_nested");
        let workspace = base.join("ws");
        let ext = base.join("output_base/external");
        let ext_dir = ext.join("ext_dir");
        let cache_ext = base.join("cache/repos/v1/contents/abc/cached_ext");

        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(ext_dir.join("sub")).unwrap();
        fs::create_dir_all(cache_ext.join("sub")).unwrap();
        fs::write(workspace.join("MODULE.bazel"), "module(name = \"root\")\n").unwrap();
        fs::write(ext_dir.join("MODULE.bazel"), "module(name = \"ext_dir\")\n").unwrap();
        fs::write(ext_dir.join("sub/a.bzl"), "A = 1\n").unwrap();
        fs::write(
            cache_ext.join("MODULE.bazel"),
            "module(name = \"cached_ext\")\n",
        )
        .unwrap();
        fs::write(cache_ext.join("sub/b.bzl"), "B = 2\n").unwrap();

        std::os::unix::fs::symlink(&cache_ext, ext.join("cached_ext+")).unwrap();

        let interner = Arc::new(PathInterner::default());
        let (tx, _rx) = crossbeam_channel::unbounded();
        let loader = DefaultFileLoader::new(
            Arc::new(NestedMockBazelClient),
            interner,
            workspace,
            None,
            ext,
            tx,
            true,
        );

        let ext_file = ext_dir.join("sub/a.bzl");
        let cached_file = cache_ext.join("sub/b.bzl");
        assert_eq!(loader.standalone_nested_root(&ext_file), None);
        assert_eq!(loader.standalone_nested_root(&cached_file), None);
        assert!(loader.nested_workspace_for_root(&ext_dir).is_none());
        assert!(loader.nested_workspace_for_root(&cache_ext).is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn open_already_indexed_unchanged_file_avoids_salsa_change() {
        let base = make_temp_dir("open_unchanged");
        let workspace = base.join("ws");
        let ext = base.join("output_base/external");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::write(workspace.join("MODULE.bazel"), "module(name = \"root\")\n").unwrap();
        let build_path = workspace.join("BUILD.bazel");
        let contents = "exports_files([\"a\"])\n".to_string();
        fs::write(&build_path, &contents).unwrap();

        let interner = Arc::new(PathInterner::default());
        let mut dm = DocumentManager::new(interner, workspace, ext);

        dm.load_disk_file(build_path.clone(), contents.clone());
        let (sessions_changed, initial_changes) = dm.take_changes();
        assert_eq!(initial_changes.len(), 1);
        assert!(!sessions_changed);
        let file_id = dm.lookup_by_path_buf(&build_path).unwrap();
        assert!(dm.stamp(file_id).is_none());

        dm.open(build_path, 1, contents);
        let (sessions_changed, changes) = dm.take_changes();
        assert!(changes.is_empty());
        assert!(sessions_changed);
        assert_eq!(dm.stamp(file_id).unwrap().version, 1);

        let _ = fs::remove_dir_all(&base);
    }
}
