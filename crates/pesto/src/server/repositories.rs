//! One active batch at a time. An automatic attempt, even a failed one,
//! suppresses further requests from reanalysis until a user retries or the
//! workspace configuration changes.
use std::mem;
use std::sync::Arc;

use log::debug;
use log::error;
use pesto_common::FileId;
use rustc_hash::FxHashSet;

use super::Server;
use crate::event_loop::FetchExternalRepoRequest;
use crate::event_loop::FetchExternalReposProgress;
use crate::event_loop::Task;

#[derive(Default)]
pub(super) struct Fetches {
    attempted: FxHashSet<String>,
    failed: FxHashSet<String>,
    pending: FxHashSet<String>,
    files: FxHashSet<FileId>,
    active: Option<(u64, FxHashSet<String>)>,
}

const FETCH_PROGRESS: &str = "FetchExternalRepos";

impl Server {
    pub(crate) fn start_mapping_job(&self) {
        if let Some(job) = self.loader.take_mapping_job() {
            self.bg_task_pool
                .spawn(move || Task::MappingsLoaded(job.run()));
        }
    }

    pub(crate) fn mapping_failed(&mut self, generation: u64) {
        if generation == self.loader.mapping_generation() && self.loader.has_mapping_failures() {
            self.update_bazel_status();
        }
    }

    pub(crate) fn apply_mappings(&mut self, batch: crate::document::MappingBatch) {
        if self.loader.apply_mappings(batch) {
            self.update_bazel_status();
            self.loader.prefetch_direct_dependencies();
            self.analysis.invalidate_workspace_index();
            self.workspace.changed();
            self.start_external_indexing();
            self.analysis.invalidate_type_inference();
            self.recheck_open_files();
        }
    }

    pub(crate) fn fetch_progress(&mut self, progress: FetchExternalReposProgress) {
        match progress {
            FetchExternalReposProgress::Begin(repos) => {
                let mut repos = repos.into_iter().collect::<Vec<_>>();
                repos.sort_unstable();
                let title = format!(
                    "Fetching external repositories: \"{}\"",
                    repos.join("\", \"")
                );
                self.begin_progress(FETCH_PROGRESS, title);
            }
            FetchExternalReposProgress::End(files, failed_repos) => {
                self.finish_fetches(files, failed_repos);
                self.end_progress(FETCH_PROGRESS, None);
            }
        }
    }

    pub(super) fn reset_fetches(&mut self) {
        // Drain the old batch before admitting work for the new configuration.
        self.repos = Fetches {
            active: self.repos.active.take(),
            ..Default::default()
        };
    }

    pub(crate) fn request_repo(&mut self, request: FetchExternalRepoRequest) {
        if !self.bazel.ready()
            || request.generation != self.loader.mapping_generation()
            || !self.repos.attempted.insert(request.repo.clone())
        {
            return;
        }
        if self.config.fetch_repositories {
            self.repos.pending.insert(request.repo);
            self.repos.files.insert(request.file_id);
        } else {
            self.repos.failed.insert(request.repo);
            self.update_bazel_status();
        }
    }

    pub(crate) fn start_pending_fetches(&mut self) {
        if self.repos.pending.is_empty() || self.repos.active.is_some() {
            return;
        }
        let repos = mem::take(&mut self.repos.pending);
        let files = mem::take(&mut self.repos.files);
        let bazel_client = Arc::clone(&self.bazel_client);
        let bzlmod_enabled = self.bazel.bzlmod();
        self.repos.active = Some((self.loader.mapping_generation(), repos.clone()));
        self.bg_task_pool.spawn_with_sender(move |sender| {
            let _ = sender.send(Task::FetchExternalRepos(FetchExternalReposProgress::Begin(
                repos.clone(),
            )));

            let failed_repos = if bzlmod_enabled {
                let repo_list: Vec<String> = repos.iter().cloned().collect();
                debug!("fetching external repositories: {repo_list:?}");
                let failed = bazel_client.fetch_repos(&repo_list);
                for repo in &failed {
                    error!("failed to fetch external repository \"@@{repo}\"");
                }
                failed
            } else {
                let mut failed = Vec::new();
                for repo in &repos {
                    debug!("fetching external repository \"@@{repo}\"");
                    if let Err(err) = bazel_client.null_query_external_repo_targets(repo) {
                        failed.push(repo.clone());
                        error!("failed to fetch external repository \"@@{repo}\": {err}");
                    }
                }
                failed
            };

            let _ = sender.send(Task::FetchExternalRepos(FetchExternalReposProgress::End(
                files,
                failed_repos,
            )));
        });
    }

    fn finish_fetches(&mut self, files: FxHashSet<FileId>, failed: Vec<String>) {
        let Some((generation, repos)) = self.repos.active.take() else {
            return;
        };
        if generation != self.loader.mapping_generation() {
            return;
        }
        if failed.len() < repos.len() {
            self.loader.retry_failed_mappings();
        }
        self.repos.failed.retain(|repo| !repos.contains(repo));
        self.repos.failed.extend(failed);
        self.force_analysis_for_files.extend(files);
        self.recheck_dependencies();
        self.update_bazel_status();
    }

    fn recheck_dependencies(&mut self) {
        self.loader.clear_load_cache();
        self.analysis.invalidate_type_inference();
        self.recheck_open_files();
    }

    pub(super) fn retry_dependencies(&mut self) {
        if self.loader.has_mapping_failures() {
            self.loader.retry_failed_mappings();
            self.recheck_dependencies();
        }
        if self.config.fetch_repositories {
            for repo in &self.repos.failed {
                if !self
                    .repos
                    .active
                    .as_ref()
                    .is_some_and(|(_, batch)| batch.contains(repo))
                {
                    self.repos.pending.insert(repo.clone());
                }
            }
        } else {
            // A repository may have been materialized out of band. Retry
            // local resolution without overriding the user's fetch policy.
            self.repos.failed.clear();
            self.repos.attempted.clear();
            self.recheck_dependencies();
        }
        self.update_bazel_status();
    }

    // One successful background operation must not clear an unrelated failure.
    pub(super) fn update_bazel_status(&mut self) {
        if !self.bazel.ready() {
            return;
        }
        let failures = &self.repos.failed;
        let (state, detail) = if let Some(repo) = failures.iter().min() {
            if !self.config.fetch_repositories {
                (
                    "partial",
                    format!("Missing @@{repo}. Automatic repository fetching is disabled."),
                )
            } else if failures.iter().all(|repo| {
                self.repos.pending.contains(repo)
                    || self
                        .repos
                        .active
                        .as_ref()
                        .is_some_and(|(_, batch)| batch.contains(repo))
            }) {
                ("waiting", "Retrying missing repositories.".into())
            } else {
                (
                    "partial",
                    format!("Failed to fetch @@{repo}. Retry Bazel to try again."),
                )
            }
        } else if self.loader.has_mapping_failures() {
            (
                "partial",
                "Repository mapping unavailable. Retry Bazel to refresh.".into(),
            )
        } else if self.target_queries.failed {
            (
                "partial",
                "Target query failed. Retry or save the BUILD file to refresh.".into(),
            )
        } else {
            ("ready", "Workspace configuration loaded.".into())
        };
        if self.workspace.bazel != state || self.workspace.message != detail {
            self.workspace_status(state, &detail);
        }
    }
}
