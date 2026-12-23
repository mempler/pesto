//! A full query is only needed at startup or after root configuration changes.
//! BUILD saves share one trailing refresh across the affected packages.
use std::mem;
use std::path::MAIN_SEPARATOR;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use log::error;
use rustc_hash::FxHashSet;

use super::Server;
use crate::event_loop::RefreshAllWorkspaceTargetsProgress;
use crate::event_loop::Task;

const TARGETS_REFRESH_COOLDOWN: Duration = Duration::from_secs(5);
const TARGETS_PROGRESS: &str = "RefreshAllWorkspaceTargets";

#[derive(Default)]
pub(super) struct TargetQueries {
    running: bool,
    trailing: bool,
    last_refresh: Option<Instant>,
    full: bool,
    pending: FxHashSet<String>,
    active: Vec<String>,
    superseded: FxHashSet<String>,
    pub(super) failed: bool,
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
    pub(super) fn clear_schedule(&mut self) {
        self.trailing = false;
        self.last_refresh = None;
    }

    fn start(&mut self) -> Vec<String> {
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
    #[cfg(test)]
    pub(crate) fn simulate_target_refresh_at(&mut self, last: Instant) {
        self.target_queries.last_refresh = Some(last);
    }

    #[cfg(test)]
    pub(crate) fn waiting_for_target_cooldown(&self) -> bool {
        self.target_queries.trailing && !self.target_queries.running
    }

    // A save during cooldown must trigger a trailing query even if the client
    // sends no more messages. Running queries check for saves on completion.
    pub(crate) fn target_refresh_timer(&self) -> crossbeam_channel::Receiver<Instant> {
        let query = &self.target_queries;
        match query.last_refresh {
            Some(last) if query.trailing && !query.running => {
                crossbeam_channel::at(last + TARGETS_REFRESH_COOLDOWN)
            }
            _ => crossbeam_channel::never(),
        }
    }

    pub(crate) fn target_query_progress(&mut self, progress: RefreshAllWorkspaceTargetsProgress) {
        match progress {
            RefreshAllWorkspaceTargetsProgress::Begin => {
                self.begin_progress(TARGETS_PROGRESS, "Refreshing Bazel targets".into());
            }
            RefreshAllWorkspaceTargetsProgress::End(targets) => {
                self.target_queries.running = false;
                // Only saves start a cooldown. Startup must not delay the first save.
                if self.target_queries.last_refresh.is_some() {
                    self.target_queries.last_refresh = Some(Instant::now());
                }
                self.finish_targets(targets);
                self.end_progress(TARGETS_PROGRESS, None);
                if mem::take(&mut self.target_queries.trailing) {
                    self.target_queries.last_refresh = None;
                    self.refresh_all_workspace_targets();
                }
            }
        }
    }

    pub(crate) fn refresh_all_workspace_targets(&mut self) {
        if !self.bazel.ready() || !self.config.query_targets {
            return;
        }
        if self.target_queries.running
            || self
                .target_queries
                .last_refresh
                .is_some_and(|t| t.elapsed() < TARGETS_REFRESH_COOLDOWN)
        {
            self.target_queries.trailing = true;
            return;
        }

        self.target_queries.trailing = false;
        self.target_queries.last_refresh = Some(Instant::now());
        self.spawn_target_query();
    }

    pub(super) fn start_initial_target_query(&mut self) {
        if self.config.query_targets {
            self.target_queries.last_refresh = None;
            if self.target_queries.running {
                self.target_queries.trailing = true;
                return;
            }
            self.spawn_target_query();
        }
    }

    fn spawn_target_query(&mut self) {
        let bazel_client = Arc::clone(&self.bazel_client);

        let packages = self.target_queries.start();
        self.target_queries.running = true;
        self.bg_task_pool.spawn_with_sender(move |sender| {
            let _ = sender.send(Task::RefreshAllWorkspaceTargets(
                RefreshAllWorkspaceTargetsProgress::Begin,
            ));

            let result = if packages.is_empty() {
                bazel_client.query_all_workspace_targets()
            } else {
                bazel_client.query_package_targets(&packages)
            };
            let targets = match result {
                Ok(targets) => Some(targets),
                Err(err) => {
                    error!("failed to query Bazel targets: {err}");
                    None
                }
            };

            let _ = sender.send(Task::RefreshAllWorkspaceTargets(
                RefreshAllWorkspaceTargetsProgress::End(targets),
            ));
        });
    }
    pub(crate) fn refresh_package(&mut self, path: &Path) {
        if !self.config.query_targets {
            return;
        }
        let Some(package) = main_package(&self.workspace.root, path) else {
            return;
        };
        self.target_queries.superseded.insert(package.clone());
        if self.bazel.ready() {
            self.target_queries.pending.insert(package);
            self.refresh_all_workspace_targets();
        }
    }

    pub(crate) fn reset_targets(&mut self) {
        self.target_queries.full = true;
        self.target_queries.failed = false;
        self.analysis.set_all_workspace_targets(Vec::new());
        self.analysis.invalidate_workspace_index();
        self.workspace.changed();
    }

    pub(crate) fn retry_workspace(&mut self) {
        if !self.bazel.ready() {
            self.retry_bazel_init();
            return;
        }
        if self.target_queries.failed {
            self.target_queries.full = true;
            self.target_queries.last_refresh = None;
            self.refresh_all_workspace_targets();
        }
        self.retry_dependencies();
    }

    fn finish_targets(&mut self, targets: Option<Vec<String>>) {
        let query = &mut self.target_queries;
        if query.full {
            return;
        }
        let Some(mut targets) = targets else {
            query.failed = true;
            self.update_bazel_status();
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
            self.update_bazel_status();
        }
        self.workspace.changed();
        self.recheck_open_files();
    }
}
