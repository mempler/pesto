//! A full query is only needed at startup or after root configuration changes.
//! BUILD saves share one trailing refresh across the affected packages.
use std::mem;
use std::path::MAIN_SEPARATOR;
use std::path::Path;

use rustc_hash::FxHashSet;

use super::Server;

#[derive(Default)]
pub(super) struct TargetQueries {
    full: bool,
    pending: FxHashSet<String>,
    active: Vec<String>,
    superseded: FxHashSet<String>,
    failed: bool,
}

pub(super) fn main_package(root: &Path, path: &Path) -> Option<String> {
    if !pesto_bazel::is_build_file_name(path.file_name()?.to_str()?)
        || crate::workspace::root_for(path, root) != root
    {
        return None;
    }
    Some(
        path.parent()?
            .strip_prefix(root)
            .ok()?
            .to_string_lossy()
            .replace(MAIN_SEPARATOR, "/"),
    )
}

impl TargetQueries {
    pub(super) fn start(&mut self) -> Vec<String> {
        self.superseded.clear();
        self.active = if mem::take(&mut self.full) {
            self.pending.clear();
            Vec::new()
        } else {
            self.pending.drain().collect()
        };
        self.active.clone()
    }
}

impl Server {
    pub(crate) fn refresh_package(&mut self, path: &Path) {
        if !self.config.args.enable_label_completions {
            return;
        }
        let Some(package) = main_package(&self.workspace.root, path) else {
            return;
        };
        self.target_queries.superseded.insert(package.clone());
        if self.bazel_ready {
            self.target_queries.pending.insert(package);
            self.refresh_all_workspace_targets();
        }
    }

    pub(crate) fn reset_targets(&mut self) {
        self.target_queries.full = true;
        self.analysis.set_all_workspace_targets(Vec::new());
        self.analysis.invalidate_workspace_index();
        self.workspace.changed();
    }

    pub(crate) fn retry_workspace(&mut self) {
        if self.target_queries.failed && self.bazel_ready {
            self.target_queries.full = true;
            self.last_targets_refresh = None;
            self.refresh_all_workspace_targets();
        } else if self.bazel_ready && self.workspace.bazel == "partial" && self.config.args.no_fetch
        {
            // Recheck local files after the user materialized a dependency.
            // A retry never overrides the user's fetch policy.
            self.fetched_repos.clear();
            self.loader.clear_load_cache();
            self.analysis.invalidate_type_inference();
            self.force_analysis_for_files
                .extend(self.document_manager.read().open_file_ids());
            self.workspace_status("ready", "Rechecking locally available dependencies.");
        } else {
            self.retry_bazel_init();
        }
    }

    pub(crate) fn finish_targets(&mut self, targets: Option<Vec<String>>) {
        let query = &mut self.target_queries;
        if query.full {
            return;
        }
        let Some(mut targets) = targets else {
            query.failed = true;
            self.workspace_status(
                "partial",
                "Target query failed. Retry or save the BUILD file to refresh.",
            );
            return;
        };
        // Watchers may report an unrelated disk write while the editor
        // still has a draft. Only the current session can tell them apart.
        let documents = self.document_manager.read();
        let drafts: FxHashSet<_> = documents
            .open_file_ids()
            .into_iter()
            .filter(|id| documents.has_draft(*id))
            .filter_map(|id| main_package(&self.workspace.root, &documents.lookup_by_file_id(id)))
            .collect();
        drop(documents);
        targets.retain(|label| {
            let Some((pkg, _)) = label
                .trim_start_matches('@')
                .strip_prefix("//")
                .and_then(|s| s.split_once(':'))
            else {
                return false;
            };
            !drafts.contains(pkg) && !query.superseded.contains(pkg)
        });
        if query.active.is_empty() {
            self.analysis.set_all_workspace_targets(targets);
        } else {
            self.analysis
                .replace_package_targets(&query.active, targets);
        }
        if mem::take(&mut query.failed) {
            self.workspace_status("ready", "Target query completed.");
        }
        self.workspace.changed();
        self.force_analysis_for_files
            .extend(self.document_manager.read().open_file_ids());
    }
}
