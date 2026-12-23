//! Repository metadata is read synchronously by the batch checker. The editor
//! only consults completed entries and queues misses. A single worker handles
//! one batch at a time, never borrowing an analysis snapshot or a cache lock.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use pesto_bazel::client::BazelClient;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::DefaultFileLoader;
use crate::event_loop::Task;

type RepoMap = HashMap<String, String>;

pub(super) const MAX_OUTSTANDING: usize = 256;
pub(super) const BATCH_SIZE: usize = 16;

#[derive(Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Synchronous,
    Background,
    LocalOnly,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum Key {
    Repo(String),
    Nested(PathBuf),
}

#[derive(Debug)]
pub(super) struct NestedWorkspace {
    pub(super) workspace: PathBuf,
    pub(super) workspace_name: Option<String>,
    pub(super) external_output_base: PathBuf,
    pub(super) bzlmod_enabled: bool,
    pub(super) mapping: RepoMap,
    mapping_failed: bool,
}

#[derive(Debug, Clone)]
enum Entry {
    Repo(Arc<RepoMap>),
    Nested(Option<Arc<NestedWorkspace>>),
}

#[derive(Default)]
pub(super) struct Cache {
    mode: Mode,
    // A loader belongs to one workspace. A change to its output base or
    // configuration starts a new generation even if the root path is unchanged.
    pub(super) generation: u64,
    ready: FxHashMap<Key, Entry>,
    // Keep failed lookups separate from valid empty mappings. A failed
    // prefetch stays speculative until an importer actually requests it.
    failed: FxHashSet<Key>,
    outstanding: FxHashSet<Key>,
    speculative: FxHashSet<Key>,
    prefetched: bool,
    pending: VecDeque<Key>,
    scheduled: bool,
    active: bool,
}

impl Cache {
    pub(super) fn cached_repository(&self, from: &str, apparent: &str) -> Option<String> {
        let Entry::Repo(mapping) = self.ready.get(&Key::Repo(from.to_owned()))? else {
            return None;
        };
        mapping.get(apparent).cloned()
    }

    pub(super) fn invalidate(&mut self) {
        self.generation += 1;
        self.ready.clear();
        self.failed.clear();
        self.pending.clear();
        self.speculative.clear();
        self.prefetched = false;
        self.outstanding.clear();
        // Keep the existing wakeup or worker. Its completion will either
        // discard obsolete data or wake the next generation of requests.
    }

    pub(super) fn local_only(&self) -> bool {
        self.mode == Mode::LocalOnly
    }

    fn schedule(&mut self, loader: &DefaultFileLoader) {
        if !self.active && !self.scheduled && !self.pending.is_empty() {
            self.scheduled = loader
                .fetch_repo_sender
                .send(Task::MappingRequested)
                .is_ok();
        }
    }
}

pub(crate) struct MappingJob {
    generation: u64,
    client: Arc<dyn BazelClient>,
    keys: Vec<Key>,
}

#[derive(Debug)]
pub(crate) struct MappingBatch {
    generation: u64,
    entries: Vec<(Key, Entry, bool)>,
}

impl MappingJob {
    pub(crate) fn run(self) -> MappingBatch {
        let repos: Vec<_> = self
            .keys
            .iter()
            .filter_map(|key| match key {
                Key::Repo(repo) => Some(repo.as_str()),
                Key::Nested(_) => None,
            })
            .collect();
        let mut maps = if repos.is_empty() {
            HashMap::new()
        } else {
            self.client
                .dump_repo_mappings(&repos)
                .unwrap_or_else(|err| {
                    log::warn!("Failed to load repository mappings: {err}");
                    HashMap::new()
                })
        };
        let entries = self
            .keys
            .into_iter()
            .map(|key| {
                let (entry, failed) = match &key {
                    Key::Repo(repo) => {
                        let map = maps.remove(repo);
                        let failed = map.is_none();
                        (Entry::Repo(Arc::new(map.unwrap_or_default())), failed)
                    }
                    Key::Nested(root) => {
                        let nested = read_nested(self.client.as_ref(), root);
                        let failed = nested.as_ref().is_none_or(|ws| ws.mapping_failed);
                        (Entry::Nested(nested), failed)
                    }
                };
                (key, entry, failed)
            })
            .collect();
        MappingBatch {
            generation: self.generation,
            entries,
        }
    }
}

fn read_nested(client: &dyn BazelClient, root: &Path) -> Option<Arc<NestedWorkspace>> {
    let nested = client.for_workspace(root)?;
    let info = nested
        .info()
        .inspect_err(|err| {
            log::warn!(
                "Failed to initialize nested workspace {}: {err}",
                root.display()
            );
        })
        .ok()?;
    let bzlmod_enabled = crate::bazel::is_bzlmod_enabled(&info.release, &info.starlark_semantics);
    let mapping = if bzlmod_enabled {
        nested
            .dump_repo_mapping("")
            .inspect_err(|err| {
                log::warn!(
                    "Failed to load repository mapping for {}: {err}",
                    root.display()
                );
            })
            .ok()
    } else {
        Some(HashMap::new())
    };
    Some(Arc::new(NestedWorkspace {
        workspace: info.workspace,
        workspace_name: info.workspace_name,
        external_output_base: info.output_base.join("external"),
        bzlmod_enabled,
        mapping_failed: mapping.is_none(),
        mapping: mapping.unwrap_or_default(),
    }))
}

impl DefaultFileLoader {
    pub(crate) fn has_mapping_failures(&self) -> bool {
        let cache = self.mappings.lock();
        cache
            .failed
            .iter()
            .any(|key| !cache.speculative.contains(key))
    }

    pub(crate) fn retry_failed_mappings(&self) {
        let mut cache = self.mappings.lock();
        for key in cache.failed.clone() {
            if cache.outstanding.contains(&key) {
                continue;
            }
            cache.ready.remove(&key);
            if cache.speculative.remove(&key) || cache.outstanding.len() >= MAX_OUTSTANDING {
                // Retry these lazily on the next read, keeping admission bounded.
                cache.failed.remove(&key);
            } else {
                cache.outstanding.insert(key.clone());
                cache.pending.push_front(key);
            }
        }
        cache.schedule(self);
    }

    pub(crate) fn enable_background_mappings(&self, local_only: bool) {
        let mut cache = self.mappings.lock();
        let mode = if local_only {
            Mode::LocalOnly
        } else {
            Mode::Background
        };
        if cache.mode != mode {
            cache.mode = mode;
            cache.invalidate();
            drop(cache);
            self.clear_load_cache();
        }
    }

    pub(crate) fn prefetch_direct_dependencies(&self) {
        let mut cache = self.mappings.lock();
        if cache.prefetched || cache.mode != Mode::Background {
            return;
        }
        let Some(Entry::Repo(root)) = cache.ready.get(&Key::Repo(String::new())).cloned() else {
            return;
        };
        cache.prefetched = true;
        // Leave half the queue available for on-demand and nested lookups.
        for repo in root.values().filter(|name| !name.is_empty()) {
            if cache.outstanding.len() >= MAX_OUTSTANDING / 2 {
                break;
            }
            let key = Key::Repo(repo.clone());
            if !cache.ready.contains_key(&key) && cache.outstanding.insert(key.clone()) {
                cache.speculative.insert(key.clone());
                cache.pending.push_back(key);
            }
        }
        cache.schedule(self);
    }

    pub(crate) fn request_root_mapping(&self) {
        if self.info.read().bzlmod_enabled {
            self.repository_mapping("");
        }
    }

    fn lookup(&self, key: Key) -> Option<Entry> {
        let mut cache = self.mappings.lock();
        if let Some(entry) = cache.ready.get(&key).cloned() {
            if cache.speculative.remove(&key) {
                let _ = self
                    .fetch_repo_sender
                    .send(Task::MappingFailed(cache.generation));
            }
            return Some(entry);
        }
        match cache.mode {
            Mode::LocalOnly => None,
            Mode::Background => {
                // A request now depends on this entry, even if it is in flight.
                cache.speculative.remove(&key);
                if cache.outstanding.len() < MAX_OUTSTANDING
                    && cache.outstanding.insert(key.clone())
                {
                    cache.pending.push_front(key);
                    cache.schedule(self);
                }
                None
            }
            Mode::Synchronous => {
                let generation = cache.generation;
                drop(cache);
                let entry = match &key {
                    Key::Repo(repo) => Entry::Repo(Arc::new(
                        self.bazel_client
                            .dump_repo_mapping(repo)
                            .unwrap_or_default(),
                    )),
                    Key::Nested(root) => {
                        Entry::Nested(read_nested(self.bazel_client.as_ref(), root))
                    }
                };
                let mut cache = self.mappings.lock();
                if cache.generation != generation {
                    return None;
                }
                cache.ready.insert(key, entry.clone());
                Some(entry)
            }
        }
    }

    pub(crate) fn repository_mapping(&self, repo: &str) -> Option<Arc<RepoMap>> {
        match self.lookup(Key::Repo(repo.to_owned()))? {
            Entry::Repo(mapping) => Some(mapping),
            Entry::Nested(_) => unreachable!(),
        }
    }

    pub(super) fn nested_workspace(&self, root: &Path) -> Option<Arc<NestedWorkspace>> {
        match self.lookup(Key::Nested(root.to_owned()))? {
            Entry::Nested(nested) => nested,
            Entry::Repo(_) => unreachable!(),
        }
    }

    pub(crate) fn take_mapping_job(&self) -> Option<MappingJob> {
        let mut cache = self.mappings.lock();
        cache.scheduled = false;
        if cache.active || cache.pending.is_empty() {
            return None;
        }
        cache.active = true;
        // A nested workspace needs its own Bazel invocation and should not
        // hold up publication of a batch of already cached repositories.
        let count = cache
            .pending
            .iter()
            .take(BATCH_SIZE)
            .take_while(|key| matches!(key, Key::Repo(_)))
            .count()
            .max(1);
        Some(MappingJob {
            generation: cache.generation,
            client: Arc::clone(&self.bazel_client),
            keys: cache.pending.drain(..count).collect(),
        })
    }

    pub(crate) fn apply_mappings(&self, batch: MappingBatch) -> bool {
        let mut cache = self.mappings.lock();
        cache.active = false;
        let mut needed = false;
        if batch.generation == cache.generation {
            for (key, entry, failed) in batch.entries {
                needed |= !cache.speculative.contains(&key);
                if failed {
                    cache.failed.insert(key.clone());
                } else {
                    cache.failed.remove(&key);
                    cache.speculative.remove(&key);
                }
                cache.outstanding.remove(&key);
                cache.ready.insert(key, entry);
            }
        }
        cache.schedule(self);
        needed
    }
}
