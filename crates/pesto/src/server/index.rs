//! Local files are available independently of Bazel startup. Discovering the
//! output base only adds an external scan, even if the local one is in flight.
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use log::info;
use rustc_hash::FxHashSet;

use super::Server;
use crate::event_loop::Task;
use crate::workspace::IgnoreRules;
use crate::workspace::api_context_for_workspace_path;

type RepoMap = HashMap<String, String>;

#[derive(Default)]
pub(super) struct Index {
    local: Option<Scan>,
    pub(super) local_complete: bool,
    finished: bool,
    external_output_base: Option<PathBuf>,
    external: Option<(Scan, Arc<RepoMap>)>,
}

struct Scan {
    root: PathBuf,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        // Replacing a scope invalidates both an active walk and a completed
        // result still in the event queue. Shutdown drops both scopes.
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub(crate) struct IndexedFiles {
    files: Vec<(PathBuf, String)>,
    cancelled: Arc<AtomicBool>,
    // Only the local scan can unblock target renames.
    local_complete: Option<(bool, IgnoreRules)>,
}

impl Server {
    pub(crate) fn spawn_workspace_indexing(
        &mut self,
        workspace: PathBuf,
        external_output_base: PathBuf,
    ) {
        if self
            .index
            .local
            .as_ref()
            .is_none_or(|scan| scan.root != workspace)
        {
            let cancelled = Arc::new(AtomicBool::new(false));
            self.index = Index {
                local: Some(Scan {
                    root: workspace.clone(),
                    cancelled: Arc::clone(&cancelled),
                }),
                ..Default::default()
            };
            self.bg_task_pool.spawn(move || {
                let mut rules = IgnoreRules::default();
                let (files, complete) =
                    collect_workspace_starlark_files(&workspace, &cancelled, &mut rules);
                Task::WorkspaceFilesIndexed(IndexedFiles {
                    files,
                    cancelled,
                    local_complete: Some((complete, rules)),
                })
            });
        }
        self.index.external_output_base = self.bazel.bzlmod().then_some(external_output_base);
        self.start_external_indexing();
    }

    pub(crate) fn rescan_workspace(&mut self) {
        let Some(local) = self.index.local.take() else {
            return;
        };
        let base = self.index.external_output_base.clone().unwrap_or_default();
        self.workspace.changed();
        self.spawn_workspace_indexing(local.root.clone(), base);
    }

    pub(crate) fn start_external_indexing(&mut self) {
        let (Some(local), Some(base)) = (&self.index.local, &self.index.external_output_base)
        else {
            self.index.external = None;
            return;
        };
        // Reuse the editor's mapping prefetch. A miss queues the lookup and
        // MappingsLoaded will revisit this method once data is available.
        let Some(mapping) = self.loader.repository_mapping("") else {
            self.index.external = None;
            return;
        };
        if self
            .index
            .external
            .as_ref()
            .is_some_and(|(scan, previous)| {
                scan.root == *base && (Arc::ptr_eq(previous, &mapping) || *previous == mapping)
            })
        {
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.index.external = Some((
            Scan {
                root: base.clone(),
                cancelled: Arc::clone(&cancelled),
            },
            Arc::clone(&mapping),
        ));
        let workspace = local.root.clone();
        let base = base.clone();
        self.bg_task_pool.spawn(move || {
            let files = collect_external_repo_bzl_files(&mapping, &cancelled, &workspace, &base);
            Task::WorkspaceFilesIndexed(IndexedFiles {
                files,
                cancelled,
                local_complete: None,
            })
        });
    }

    pub(crate) fn apply_indexed_files(&mut self, result: IndexedFiles) {
        if result.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let count = result.files.len();
        if let Some((complete, rules)) = result.local_complete {
            self.document_manager.write().apply_ignore_rules(rules);
            self.index.local_complete = complete;
            self.index.finished = true;
            self.workspace.changed();
            info!("indexed {count} workspace Starlark files");
        } else {
            info!("indexed {count} external .bzl/.scl files");
        }
        let mut documents = self.document_manager.write();
        for (path, contents) in result.files {
            documents.load_indexed_file(path, contents);
        }
    }
}

const MAX_EXTERNAL_INDEXED_FILES: usize = 300;
const MAX_INDEXED_FILES: usize = 5_000;
const MAX_INDEXED_FILE_BYTES: u64 = 1_048_576;

fn collect_workspace_starlark_files(
    workspace: &Path,
    cancelled: &AtomicBool,
    rules: &mut IgnoreRules,
) -> (Vec<(PathBuf, String)>, bool) {
    let mut complete = true;
    let mut files = Vec::new();
    for entry in rules.discover(workspace, workspace, &[]) {
        if cancelled.load(Ordering::Relaxed) {
            return (Vec::new(), false);
        }
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if api_context_for_workspace_path(workspace, path).is_none() {
            continue;
        }
        if files.len() >= MAX_INDEXED_FILES {
            complete = false;
            break;
        }
        if !entry
            .metadata()
            .is_ok_and(|metadata| metadata.len() <= MAX_INDEXED_FILE_BYTES)
        {
            complete = false;
            continue;
        }
        match fs::read_to_string(path) {
            Ok(contents) => files.push((path.to_path_buf(), contents)),
            Err(_) => complete = false,
        }
    }

    (files, complete)
}

fn collect_external_repo_bzl_files(
    mapping: &RepoMap,
    cancelled: &AtomicBool,
    workspace: &Path,
    external_output_base: &Path,
) -> Vec<(PathBuf, String)> {
    if !external_output_base.is_dir() {
        return Vec::new();
    }
    let canonical_workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut seen_repos = FxHashSet::default();
    let mut files = Vec::new();

    for (apparent, canonical) in mapping {
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if files.len() >= MAX_EXTERNAL_INDEXED_FILES {
            break;
        }
        if apparent.is_empty()
            || canonical.is_empty()
            || canonical == "_main"
            || canonical == "__main__"
            || !seen_repos.insert(canonical)
        {
            continue;
        }
        let repo_dir = external_output_base.join(canonical);
        if !repo_dir.is_dir() {
            continue;
        }
        let canon_repo_dir = repo_dir.canonicalize().unwrap_or_else(|_| repo_dir.clone());
        if !canonical_workspace.as_os_str().is_empty()
            && canon_repo_dir.starts_with(&canonical_workspace)
        {
            continue;
        }
        let walker = walkdir::WalkDir::new(&repo_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 || !entry.file_type().is_dir() {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                !(name.starts_with('.')
                    || matches!(
                        name.as_ref(),
                        "private" | "internal" | "tests" | "test" | "examples" | "docs"
                    ))
            });
        for entry in walker.flatten() {
            if cancelled.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if files.len() >= MAX_EXTERNAL_INDEXED_FILES {
                break;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("bzl" | "scl")
            ) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.len() > MAX_INDEXED_FILE_BYTES {
                continue;
            }
            if let Ok(contents) = fs::read_to_string(path) {
                let canon_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                files.push((canon_path, contents));
            }
        }
    }

    files
}

/// Revisions are scoped to this server, not the editor's multi-root window.
/// Only the worker builds the lazy index. A burst of changes needs at most one
/// in-flight summary and one follow-up for the newest revision.
#[derive(Default)]
pub(crate) struct WorkspaceState {
    pub(crate) root: PathBuf,
    pub(super) bazel: String,
    pub(super) message: String,
    pub(crate) revision: u64,
    published: u64,
    summarizing: bool,
    repositories: Vec<String>,
    incomplete: bool,
}

impl WorkspaceState {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            bazel: "waiting".into(),
            repositories: vec![String::new()],
            revision: 1,
            ..Default::default()
        }
    }

    pub(crate) fn changed(&mut self) {
        self.revision += 1;
    }
}

impl Server {
    pub(crate) fn index_status(&self) -> serde_json::Value {
        let w = &self.workspace;
        let index = if !self.config.workspace_indexing {
            "disabled"
        } else if !self.index.finished || w.published != w.revision {
            "loading"
        } else if !self.index.local_complete || w.incomplete {
            "partial"
        } else {
            "ready"
        };
        serde_json::json!({"rootUri":crate::convert::url_from_path_buf(&w.root),
            "bazel":w.bazel,"message":w.message,"index":index,"revision":w.revision,
            "repositories":w.repositories})
    }

    pub(crate) fn schedule_index_status(&mut self) {
        let w = &mut self.workspace;
        if !self.config.client.workspace_index || w.summarizing || w.published == w.revision {
            return;
        }
        w.summarizing = true;
        self.requests.queue_index_summary();
    }

    pub(crate) fn start_index_summary(&self) {
        let revision = self.workspace.revision;
        let snapshot = self.analysis.snapshot();
        self.task_pool_handle.spawn(move || {
            let summary = snapshot.target_repositories().and_then(|repos| {
                snapshot
                    .target_index_incomplete()
                    .map(|partial| (repos, partial))
            });
            Task::IndexStatus(revision, summary.ok())
        });
    }

    pub(crate) fn publish_index_status(
        &mut self,
        revision: u64,
        summary: Option<(Vec<String>, bool)>,
    ) {
        self.requests.completed_scan();
        let w = &mut self.workspace;
        w.summarizing = false;
        if revision != w.revision {
            return;
        }
        let Some((repos, incomplete)) = summary else {
            return;
        };
        w.repositories = repos
            .into_iter()
            .filter(|r| r.is_empty() || r.starts_with("file:"))
            .collect();
        w.incomplete = incomplete;
        w.published = revision;
        self.send(
            lsp_server::Notification::new("pesto/workspaceChanged".into(), self.index_status())
                .into(),
        );
    }
}
