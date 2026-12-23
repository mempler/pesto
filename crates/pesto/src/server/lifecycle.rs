//! Workers load Bazel metadata off the server thread. Only the server can
//! publish the result, and only if the configuration is still current.

use std::fs;
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use pesto_bazel::Builtins;
use pesto_bazel::bazel_flags::FlagCatalog;

use super::Server;
use super::extract_module_names_from_text;
use crate::bazel::BazelContext;
use crate::event_loop::Task;

const INIT_PROGRESS: &str = "pesto/reinit";

pub(super) enum BazelState {
    LocalOnly,
    Idle,
    Loading,
    /// Configuration changed while a worker was still running. Wait for it
    /// to finish before starting one replacement, even after multiple edits.
    Superseded,
    Ready {
        bzlmod: bool,
    },
}

impl BazelState {
    pub(super) fn ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub(super) fn bzlmod(&self) -> bool {
        matches!(self, Self::Ready { bzlmod: true })
    }

    fn invalidate(&mut self) {
        *self = match self {
            Self::Loading | Self::Superseded => Self::Superseded,
            Self::Ready { .. } | Self::Idle => Self::Idle,
            Self::LocalOnly => Self::LocalOnly,
        };
    }
}

/// One outstanding operation and at most one trailing refresh. Ignore results
/// superseded by newer configuration instead of publishing stale data.
#[derive(Default)]
pub(super) enum Refresh {
    #[default]
    Idle,
    Running,
    Dirty,
}

impl Refresh {
    fn start(&mut self) -> bool {
        if matches!(self, Self::Idle) {
            *self = Self::Running;
            true
        } else {
            *self = Self::Dirty;
            false
        }
    }

    fn needs_retry(&mut self) -> bool {
        matches!(mem::take(self), Self::Dirty)
    }
}

impl Server {
    #[cfg(test)]
    pub(crate) fn enable_bzlmod_for_indexing(&mut self) {
        self.bazel = BazelState::Ready { bzlmod: true };
    }

    pub(super) fn workspace_status(&mut self, state: &str, detail: &str) {
        state.clone_into(&mut self.workspace.bazel);
        detail.clone_into(&mut self.workspace.message);
        self.workspace.changed();
        let root = self.registry.client.workspace();
        self.send_notification::<lsp_types::notification::LogMessage>(
            lsp_types::LogMessageParams {
                typ: match state {
                    "failed" => lsp_types::MessageType::ERROR,
                    "partial" => lsp_types::MessageType::WARNING,
                    _ => lsp_types::MessageType::INFO,
                },
                message: format!("[{}] Bazel {state}. {detail}", root.display()),
            },
        );
    }

    pub(super) fn start_workspace_services(
        &mut self,
        workspace: PathBuf,
        external_output_base: PathBuf,
    ) {
        if self.bazel.bzlmod() && workspace.is_dir() {
            let modules = fs::read_to_string(workspace.join("MODULE.bazel"))
                .map_or_default(|contents| extract_module_names_from_text(&contents));
            self.registry.request(modules, true);
            self.spawn_repo_mapping_prefetch();
        }
        if self.config.workspace_indexing && workspace.is_dir() {
            self.spawn_workspace_indexing(workspace, external_output_base);
        }
        if self.bazel.ready() {
            self.start_initial_target_query();
        }
    }

    pub(crate) fn reload_module_configuration(&mut self) {
        self.reset_targets();
        self.bazel_client.clear_repo_mappings();
        self.loader.clear_repo_map_cache();
        self.analysis.invalidate_type_inference();
        self.reset_fetches();
        self.recheck_open_files();
        if self.bazel.ready() {
            self.update_bazel_status();
            self.spawn_repo_mapping_prefetch();
            self.refresh_all_workspace_targets();
        } else {
            self.bazel.invalidate();
            self.retry_bazel_init();
        }
    }

    fn spawn_repo_mapping_prefetch(&self) {
        if self.bazel.bzlmod() {
            self.loader.request_root_mapping();
        }
    }

    // A Bazel selector or rc edit can change the output base, semantics,
    // repository names and builtin rules together. Keep the local index and
    // unsaved documents alive while the normal initialization path runs.
    pub(crate) fn reload_bazel_configuration(&mut self) {
        if matches!(self.bazel, BazelState::LocalOnly) {
            return;
        }
        self.bazel.invalidate();
        self.target_queries.clear_schedule();
        self.reset_targets();
        self.reset_fetches();
        self.loader.enable_background_mappings(true);
        self.start_external_indexing();
        self.bazel_client.clear_repo_mappings();
        if matches!(self.refreshing_flags, Refresh::Running) {
            self.refreshing_flags = Refresh::Dirty;
        }
        self.analysis.set_flag_catalog(FlagCatalog::empty());
        self.analysis.set_rule_defs(Builtins::default());
        self.recheck_open_files();
        self.retry_bazel_init();
    }

    pub(super) fn retry_bazel_init(&mut self) {
        if !matches!(self.bazel, BazelState::Idle) {
            return;
        }
        self.bazel = BazelState::Loading;
        self.workspace_status(
            "waiting",
            "Loading workspace metadata. Local navigation is available.",
        );
        self.begin_progress(INIT_PROGRESS, "Loading Bazel configuration".into());
        let bazel_client = Arc::clone(&self.bazel_client);
        self.bg_task_pool.spawn(move || {
            let res =
                BazelContext::new_without_flags(&*bazel_client).map_err(|err| err.to_string());
            Task::BazelReinitialized(Box::new(res))
        });
    }

    pub(crate) fn finish_bazel_init(&mut self, result: Result<BazelContext, String>) {
        if matches!(self.bazel, BazelState::Superseded) {
            self.end_progress(
                INIT_PROGRESS,
                Some("Workspace configuration changed. Retrying."),
            );
            // The old load may have written to the shared cache after the edit.
            self.bazel_client.clear_repo_mappings();
            self.bazel = BazelState::Idle;
            self.retry_bazel_init();
            return;
        }
        debug_assert!(matches!(self.bazel, BazelState::Loading));
        let message = match result {
            Ok(context) => {
                self.apply_bazel_context(context);
                self.workspace_status("ready", "Workspace configuration loaded.");
                "Bazel configuration loaded"
            }
            Err(err) => {
                self.bazel = BazelState::Idle;
                self.workspace_status(
                    "failed",
                    &format!(
                        "{err}. Using local analysis. Save a workspace configuration file to retry."
                    ),
                );
                "Bazel initialization failed"
            }
        };
        self.end_progress(INIT_PROGRESS, Some(message));
    }

    fn apply_bazel_context(&mut self, bazel_cx: BazelContext) {
        self.bazel = BazelState::Ready {
            bzlmod: bazel_cx.bzlmod_enabled,
        };
        let workspace = bazel_cx.info.workspace;
        let external_output_base = bazel_cx.info.output_base.join("external");
        self.workspace.root.clone_from(&workspace);
        self.analysis.invalidate_workspace_index();
        self.loader.update_workspace_info(
            workspace.clone(),
            bazel_cx.info.workspace_name,
            external_output_base.clone(),
            bazel_cx.bzlmod_enabled,
        );
        self.document_manager
            .write()
            .update_workspace(workspace.clone(), external_output_base.clone());
        self.analysis.set_rule_defs(bazel_cx.rules);
        self.loader.enable_background_mappings(false);
        self.refresh_flag_catalog();
        self.recheck_open_files();
        self.start_workspace_services(workspace, external_output_base);
    }

    pub(crate) fn refresh_stubs(&mut self) {
        if !self.refreshing_stubs.start() {
            return;
        }
        let paths = self.config.stub_paths.clone();
        self.bg_task_pool
            .spawn(move || Task::StubsRefreshed(crate::stubs::builtins_with_stubs(&paths)));
    }

    fn refresh_flag_catalog(&mut self) {
        if !self.bazel.ready() || !self.refreshing_flags.start() {
            return;
        }
        let bazel_client = Arc::clone(&self.bazel_client);
        self.bg_task_pool.spawn(move || {
            let catalog = crate::bazel::fetch_flag_catalog(&*bazel_client);
            Task::FlagCatalogRefreshed(catalog)
        });
    }

    pub(crate) fn finish_stubs(&mut self, builtins: Builtins) {
        if self.refreshing_stubs.needs_retry() {
            self.refresh_stubs();
            return;
        }
        self.analysis.set_builtin_globals(builtins);
        self.workspace.changed();
        self.recheck_open_files();
    }

    pub(crate) fn finish_flag_catalog(&mut self, catalog: FlagCatalog) {
        if self.refreshing_flags.needs_retry() {
            self.refresh_flag_catalog();
            return;
        }
        self.analysis.set_flag_catalog(catalog);
        self.force_analysis_for_files
            .extend(self.document_manager.read().rc_file_ids());
    }
}
