//! Interactive requests only read the registry cache. Each workspace admits
//! one background batch at a time, including lockfile and Bazel graph refreshes.
use std::mem;
use std::sync::Arc;

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use pesto_bazel::APIContext;
use pesto_bazel::bzlmod::BcrClient;
use pesto_bazel::bzlmod::GeneratedRepoSpec;
use pesto_bazel::bzlmod::ModuleMetadata;
use pesto_bazel::bzlmod::ResolvedModuleVersion;
use pesto_ide::ModuleRegistry;
use rustc_hash::FxHashSet;

use super::Server;
use crate::event_loop::Task;

const MAX_PENDING: usize = 256;
const BATCH_SIZE: usize = 16;

#[derive(Default)]
struct Pending {
    names: FxHashSet<String>,
    active: FxHashSet<String>,
    active_refresh: bool,
    refresh_local: bool,
    scheduled: bool,
}

pub(crate) struct BcrModuleRegistry {
    pub(super) client: Arc<BcrClient>,
    // The standalone checker uses synchronous local metadata.
    wake: Option<Sender<Task>>,
    pending: Mutex<Pending>,
}

impl BcrModuleRegistry {
    pub(crate) fn new(client: Arc<BcrClient>, wake: Option<Sender<Task>>) -> Self {
        Self {
            client,
            wake,
            pending: Mutex::default(),
        }
    }

    pub(crate) fn request(&self, names: Vec<String>, refresh_local: bool) {
        let Some(wake) = &self.wake else { return };
        let mut pending = self.pending.lock();
        for name in names {
            if pending.names.len() >= MAX_PENDING {
                break;
            }
            // The cache can still be cold while a worker is fetching the
            // same name. Only a configuration change needs another lookup.
            if refresh_local || pending.refresh_local || !pending.active.contains(&name) {
                pending.names.insert(name);
            }
        }
        pending.refresh_local |= refresh_local;
        if !pending.scheduled {
            pending.scheduled = wake.send(Task::BcrMetadataRequested).is_ok();
        }
    }
}

impl Server {
    pub(crate) fn publish_registry_batch(&mut self) {
        if !self.registry_batch_finished() {
            return;
        }
        // Registry updates do not invalidate reads in unrelated BUILD files.
        let documents = self.document_manager.read();
        let modules = documents.open_file_ids().into_iter().filter(|id| {
            documents
                .get(*id)
                .is_some_and(|doc| doc.info.api_context == APIContext::Module)
        });
        self.analysis_debouncer.registry_changed(modules);
        drop(documents);
        if self.config.client.inlay_hint_refresh {
            self.send_request::<lsp_types::request::InlayHintRefreshRequest>(());
        }
    }

    pub(crate) fn run_registry_batch(&self) {
        let mut pending = self.registry.pending.lock();
        let names: Vec<_> = pending
            .names
            .extract_if(|_| true)
            .take(BATCH_SIZE)
            .collect();
        let refresh_local = mem::take(&mut pending.refresh_local);
        pending.active.extend(names.iter().cloned());
        pending.active_refresh = refresh_local;
        drop(pending);
        let client = Arc::clone(&self.registry.client);
        let bazel = self.bazel.bzlmod().then(|| Arc::clone(&self.bazel_client));
        self.bg_task_pool.spawn(move || {
            if refresh_local {
                client.refresh_local_state(bazel.as_deref());
            }
            client.refresh_module_index();
            for name in names {
                let _ = client.module_metadata(&name, true);
            }
            Task::BcrMetadataLoaded
        });
    }

    pub(crate) fn registry_batch_finished(&self) -> bool {
        let mut pending = self.registry.pending.lock();
        // An index-only warmup affects future completions, not current
        // diagnostics. Discard notifications superseded by configuration.
        let publish =
            !pending.refresh_local && (pending.active_refresh || !pending.active.is_empty());
        pending.active.clear();
        pending.active_refresh = false;
        if pending.names.is_empty() && !pending.refresh_local {
            pending.scheduled = false;
        } else {
            drop(pending);
            self.run_registry_batch();
        }
        publish
    }
}

impl ModuleRegistry for BcrModuleRegistry {
    fn list_modules(&self) -> Vec<String> {
        self.client.cached_modules()
    }

    fn module_metadata(&self, name: &str, allow_network: bool) -> Option<ModuleMetadata> {
        if self.wake.is_none() {
            return self.client.module_metadata(name, allow_network);
        }
        let (metadata, stale) = self.client.cached_module_metadata(name);
        if stale && allow_network {
            self.request(vec![name.to_owned()], false);
        }
        metadata
    }

    fn resolved_version(&self, name: &str) -> Option<ResolvedModuleVersion> {
        self.client.resolved_version(name)
    }

    fn extension_generated_repos(&self, bzl_file: &str, ext_name: &str) -> Vec<String> {
        self.client.extension_generated_repos(bzl_file, ext_name)
    }

    fn extension_generated_repo_specs(
        &self,
        bzl_file: &str,
        ext_name: &str,
    ) -> Vec<GeneratedRepoSpec> {
        self.client
            .extension_generated_repo_specs(bzl_file, ext_name)
    }
}
