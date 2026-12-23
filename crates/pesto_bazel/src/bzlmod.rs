use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use parking_lot::Mutex;
use parking_lot::RwLock;
use serde::Deserialize;
use serde::Serialize;

use crate::client::BazelClient;

const DEFAULT_BCR_URL: &str = "https://bcr.bazel.build";
const BCR_GITHUB_TREE_URL: &str =
    "https://api.github.com/repos/bazelbuild/bazel-central-registry/git/trees/main:modules";

const INDEX_CACHE_TTL: Duration = Duration::from_hours(24);
const INDEX_RETRY_BACKOFF: Duration = Duration::from_secs(60);
const METADATA_MEM_OK_TTL: Duration = Duration::from_mins(15);
const METADATA_MEM_MISS_TTL: Duration = Duration::from_mins(3);
const METADATA_DISK_TTL: Duration = Duration::from_hours(6);

pub const POPULAR_BCR_MODULES: &[&str] = &[
    "abseil-cpp",
    "abseil-py",
    "apple_support",
    "aspect_bazel_lib",
    "aspect_rules_esbuild",
    "aspect_rules_js",
    "aspect_rules_lint",
    "aspect_rules_py",
    "aspect_rules_swc",
    "aspect_rules_ts",
    "bazel_features",
    "bazel_lib",
    "bazel_skylib",
    "bazel_worker_api",
    "boost",
    "boringssl",
    "buildozer",
    "bzip2",
    "cares",
    "curl",
    "gazelle",
    "gflags",
    "glog",
    "googletest",
    "grpc",
    "hermetic_cc_toolchain",
    "jsoncpp",
    "libarchive",
    "llvm-project",
    "lz4",
    "nlohmann_json",
    "openssl",
    "pcre2",
    "platforms",
    "protobuf",
    "re2",
    "rules_android",
    "rules_apple",
    "rules_cc",
    "rules_foreign_cc",
    "rules_go",
    "rules_java",
    "rules_jvm_external",
    "rules_kotlin",
    "rules_license",
    "rules_multirun",
    "rules_nodejs",
    "rules_oci",
    "rules_pkg",
    "rules_proto",
    "rules_python",
    "rules_rust",
    "rules_rust_prost",
    "rules_scala",
    "rules_shell",
    "rules_swift",
    "rules_testing",
    "sqlite3",
    "stardoc",
    "toolchains_llvm",
    "xz",
    "zlib",
    "zstd",
];

fn compare_identifier(a: &str, b: &str) -> Ordering {
    let a_num = !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit());
    let b_num = !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit());
    match (a_num, b_num) {
        (true, true) => {
            let a_trim = a.trim_start_matches('0');
            let b_trim = b.trim_start_matches('0');
            a_trim
                .len()
                .cmp(&b_trim.len())
                .then_with(|| a_trim.cmp(b_trim))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

fn compare_dotted(a: &str, b: &str) -> Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (Some(ap), Some(bp)) => {
                let ord = compare_identifier(ap, bp);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// Compares two Bzlmod versions according to Bazel's relaxed `SemVer` ordering.
pub fn compare_bzlmod_versions(a: &str, b: &str) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (false, false) => {}
    }

    let (a_rel, a_pre) = match a.split_once('-') {
        Some((rel, pre)) => (rel, Some(pre)),
        None => (a, None),
    };
    let (b_rel, b_pre) = match b.split_once('-') {
        Some((rel, pre)) => (rel, Some(pre)),
        None => (b, None),
    };

    let rel_ord = compare_dotted(a_rel, b_rel);
    if rel_ord != Ordering::Equal {
        return rel_ord;
    }

    match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(ap), Some(bp)) => compare_dotted(ap, bp),
    }
}

/// Returns `true` if `version` has a prerelease suffix (e.g. `1.0.0-rc.1`).
pub fn is_prerelease_version(version: &str) -> bool {
    version.contains('-')
}

fn sort_versions_desc(versions: &mut [String]) {
    versions.sort_by(|a, b| compare_bzlmod_versions(b, a));
}

pub fn is_valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleMetadata {
    pub name: String,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub repository: Vec<String>,
    /// Versions sorted newest-first using `compare_bzlmod_versions`.
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub yanked_versions: HashMap<String, String>,
}

impl ModuleMetadata {
    pub fn latest_non_yanked_version(&self) -> Option<&str> {
        self.versions
            .iter()
            .find(|v| !self.yanked_versions.contains_key(v.as_str()) && !is_prerelease_version(v))
            .or_else(|| {
                self.versions
                    .iter()
                    .find(|v| !self.yanked_versions.contains_key(v.as_str()))
            })
            .map(String::as_str)
    }

    pub fn contains_version(&self, version: &str) -> bool {
        self.versions.iter().any(|v| v == version)
    }

    pub fn yank_reason(&self, version: &str) -> Option<&str> {
        self.yanked_versions.get(version).map(String::as_str)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedModuleVersion {
    pub version: String,
    pub is_direct: bool,
    pub required_by: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedRepoSpec {
    pub name: String,
    pub repo_rule_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct LockfileInfo {
    pub registries: Vec<String>,
    pub known_modules: HashMap<String, Vec<String>>,
    pub resolved_versions: HashMap<String, String>,
    pub selected_yanked_versions: HashMap<String, String>,
    pub extension_repos: HashMap<String, Vec<String>>,
    pub extension_repo_specs: HashMap<String, Vec<GeneratedRepoSpec>>,
}

#[derive(Deserialize)]
struct RawMetadataJson {
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    repository: Vec<String>,
    #[serde(default)]
    versions: Vec<String>,
    #[serde(default)]
    yanked_versions: HashMap<String, String>,
}

pub fn parse_bcr_metadata_json(name: &str, contents: &str) -> anyhow::Result<ModuleMetadata> {
    let raw: RawMetadataJson = serde_json::from_str(contents)?;
    let mut versions = raw.versions;
    sort_versions_desc(&mut versions);
    versions.dedup();
    Ok(ModuleMetadata {
        name: name.to_string(),
        homepage: raw.homepage,
        repository: raw.repository,
        versions,
        yanked_versions: raw.yanked_versions,
    })
}

fn strip_repo_version_suffix(repo: &str) -> &str {
    let repo = repo
        .strip_prefix("@@")
        .or_else(|| repo.strip_prefix('@'))
        .unwrap_or(repo);
    let repo = repo.split('~').next().unwrap_or(repo);
    repo.trim_end_matches('+')
}

/// Normalizes a Bazel extension id or `(bzl_file, ext_name)` pair to a lookup key
/// matching `<repo_base>//<pkg>:<file>%<ext_name>`.
pub fn normalize_extension_key(bzl_file: &str, ext_name: &str) -> String {
    if let Some((repo, rest)) = bzl_file.split_once("//") {
        let base = strip_repo_version_suffix(repo);
        format!("{base}//{rest}%{ext_name}")
    } else {
        format!("{bzl_file}%{ext_name}")
    }
}

fn index_extension_repo_specs(
    map: &mut HashMap<String, HashMap<String, Option<String>>>,
    ext_key: &str,
    specs: impl IntoIterator<Item = (String, Option<String>)>,
) {
    let normalized = if let Some((bzl, ext)) = ext_key.split_once('%') {
        Some(normalize_extension_key(bzl, ext))
    } else {
        None
    };
    let suffix = ext_key.split_once("//").map(|(_, rest)| rest.to_string());

    for (name, rule_id) in specs {
        let insert_entry = |entry: &mut HashMap<String, Option<String>>| {
            let slot = entry.entry(name.clone()).or_insert_with(|| rule_id.clone());
            if slot.is_none() && rule_id.is_some() {
                slot.clone_from(&rule_id);
            }
        };
        insert_entry(map.entry(ext_key.to_string()).or_default());
        if let Some(norm) = &normalized {
            insert_entry(map.entry(norm.clone()).or_default());
        }
        if let Some(suf) = &suffix {
            insert_entry(map.entry(suf.clone()).or_default());
        }
    }
}

pub fn parse_lockfile(contents: &str) -> anyhow::Result<LockfileInfo> {
    let value: serde_json::Value = serde_json::from_str(contents)?;
    let mut registries = Vec::new();
    let mut seen_registries = HashSet::new();
    let mut known_modules_sets: HashMap<String, HashSet<String>> = HashMap::new();
    let mut resolved_versions: HashMap<String, String> = HashMap::new();

    if let Some(hashes) = value.get("registryFileHashes").and_then(|v| v.as_object()) {
        for url in hashes.keys() {
            if let Some((base, _)) = url.split_once("/bazel_registry.json") {
                let base = base.trim_end_matches('/').to_string();
                if !base.is_empty() && seen_registries.insert(base.clone()) {
                    registries.push(base);
                }
                continue;
            }
            if let Some((base, rest)) = url.split_once("/modules/") {
                let base = base.trim_end_matches('/').to_string();
                if !base.is_empty() && seen_registries.insert(base.clone()) {
                    registries.push(base);
                }
                let mut parts = rest.split('/');
                if let (Some(name), Some(version), Some(file)) =
                    (parts.next(), parts.next(), parts.next())
                    && !name.is_empty()
                    && !version.is_empty()
                {
                    known_modules_sets
                        .entry(name.to_string())
                        .or_default()
                        .insert(version.to_string());
                    if file == "source.json" {
                        match resolved_versions.get(name) {
                            Some(existing)
                                if compare_bzlmod_versions(existing, version) != Ordering::Less => {
                            }
                            _ => {
                                resolved_versions.insert(name.to_string(), version.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    if registries.is_empty() {
        registries.push(DEFAULT_BCR_URL.to_string());
    }

    let mut known_modules = HashMap::with_capacity(known_modules_sets.len());
    for (name, versions_set) in known_modules_sets {
        let mut versions: Vec<String> = versions_set.into_iter().collect();
        sort_versions_desc(&mut versions);
        known_modules.insert(name, versions);
    }

    let mut selected_yanked_versions = HashMap::new();
    if let Some(yanked) = value
        .get("selectedYankedVersions")
        .and_then(|v| v.as_object())
    {
        for (k, v) in yanked {
            if let Some(reason) = v.as_str() {
                selected_yanked_versions.insert(k.clone(), reason.to_string());
            }
        }
    }

    let mut ext_specs_maps: HashMap<String, HashMap<String, Option<String>>> = HashMap::new();
    if let Some(exts) = value.get("moduleExtensions").and_then(|v| v.as_object()) {
        for (ext_key, ext_val) in exts {
            if let Some(sub_entries) = ext_val.as_object() {
                for sub_val in sub_entries.values() {
                    if let Some(specs) = sub_val
                        .get("generatedRepoSpecs")
                        .and_then(|v| v.as_object())
                    {
                        index_extension_repo_specs(
                            &mut ext_specs_maps,
                            ext_key,
                            specs.iter().map(|(name, spec)| {
                                let rule_id = spec
                                    .get("repoRuleId")
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string);
                                (name.clone(), rule_id)
                            }),
                        );
                    }
                }
            }
        }
    }

    let mut extension_repos = HashMap::with_capacity(ext_specs_maps.len());
    let mut extension_repo_specs = HashMap::with_capacity(ext_specs_maps.len());
    for (k, spec_map) in ext_specs_maps {
        let mut specs: Vec<GeneratedRepoSpec> = spec_map
            .into_iter()
            .map(|(name, repo_rule_id)| GeneratedRepoSpec { name, repo_rule_id })
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        let repos: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        extension_repos.insert(k.clone(), repos);
        extension_repo_specs.insert(k, specs);
    }

    Ok(LockfileInfo {
        registries,
        known_modules,
        resolved_versions,
        selected_yanked_versions,
        extension_repos,
        extension_repo_specs,
    })
}

fn walk_mod_graph_node(
    node: &serde_json::Value,
    parent_key: Option<&str>,
    is_root: bool,
    out: &mut HashMap<String, ResolvedModuleVersion>,
    visited: &mut HashSet<String>,
) {
    let key = node
        .get("key")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let name = node
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let version = node
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    if !is_root && !name.is_empty() && !version.is_empty() {
        let is_direct = parent_key == Some("<root>");
        let entry = out
            .entry(name.to_string())
            .or_insert_with(|| ResolvedModuleVersion {
                version: version.to_string(),
                is_direct,
                required_by: Vec::new(),
            });
        if compare_bzlmod_versions(version, &entry.version) == Ordering::Greater {
            entry.version = version.to_string();
        }
        if is_direct {
            entry.is_direct = true;
        }
        if let Some(parent) = parent_key
            && parent != "<root>"
            && !entry.required_by.iter().any(|p| p == parent)
        {
            entry.required_by.push(parent.to_string());
        }
    }

    let unexpanded = node
        .get("unexpanded")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if unexpanded || (!is_root && !visited.insert(key.clone())) {
        return;
    }

    let next_parent = if is_root { "<root>" } else { key.as_str() };
    for field in ["dependencies", "indirectDependencies"] {
        if let Some(deps) = node.get(field).and_then(|v| v.as_array()) {
            for dep in deps {
                walk_mod_graph_node(dep, Some(next_parent), false, out, visited);
            }
        }
    }
}

pub fn parse_mod_graph_json(
    contents: &str,
) -> anyhow::Result<HashMap<String, ResolvedModuleVersion>> {
    let root: serde_json::Value = serde_json::from_str(contents)?;
    let mut out = HashMap::new();
    let mut visited = HashSet::new();
    walk_mod_graph_node(&root, None, true, &mut out, &mut visited);
    for info in out.values_mut() {
        info.required_by.sort();
    }
    Ok(out)
}

fn default_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("pesto").join("bcr");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        let home_path = PathBuf::from(home);
        #[cfg(target_os = "macos")]
        {
            return home_path
                .join("Library")
                .join("Caches")
                .join("pesto")
                .join("bcr");
        }
        #[cfg(not(target_os = "macos"))]
        {
            return home_path.join(".cache").join("pesto").join("bcr");
        }
    }
    std::env::temp_dir().join("pesto-bcr-cache")
}

fn is_file_fresh(path: &Path, ttl: Duration) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < ttl)
}

fn parse_bazelrc_registries(contents: &str) -> Vec<String> {
    let mut registries = Vec::new();
    let mut seen = HashSet::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut tokens = trimmed.split_whitespace();
        while let Some(tok) = tokens.next() {
            let url = if let Some(val) = tok.strip_prefix("--registry=") {
                Some(val)
            } else if tok == "--registry" {
                tokens.next()
            } else {
                None
            };
            if let Some(url) = url {
                let normalized = url.trim_end_matches('/').to_string();
                if !normalized.is_empty()
                    && (normalized.starts_with("https://")
                        || normalized.starts_with("http://")
                        || normalized.starts_with("file://"))
                    && seen.insert(normalized.clone())
                {
                    registries.push(normalized);
                }
            }
        }
    }
    registries
}

#[derive(Default)]
struct ModuleIndexState {
    modules: Vec<String>,
    remote_fetched_at: Option<Instant>,
    last_attempt_at: Option<Instant>,
}

pub struct BcrClient {
    curl: Mutex<()>,
    stopped: std::sync::atomic::AtomicBool,
    workspace: PathBuf,
    cache_dir: PathBuf,
    network_enabled: bool,
    lockfile: RwLock<LockfileInfo>,
    mod_graph: RwLock<HashMap<String, ResolvedModuleVersion>>,
    module_index: RwLock<ModuleIndexState>,
    index_fetch_lock: Mutex<()>,
    metadata_cache: RwLock<HashMap<String, (Instant, Option<ModuleMetadata>)>>,
}

impl BcrClient {
    pub fn new(workspace: PathBuf, network_enabled: bool) -> Self {
        Self::with_cache_dir(workspace, default_cache_dir(), network_enabled)
    }

    pub fn with_cache_dir(workspace: PathBuf, cache_dir: PathBuf, network_enabled: bool) -> Self {
        let client = Self {
            curl: Mutex::new(()),
            stopped: std::sync::atomic::AtomicBool::new(false),
            workspace,
            cache_dir,
            network_enabled,
            lockfile: RwLock::default(),
            mod_graph: RwLock::default(),
            module_index: RwLock::default(),
            index_fetch_lock: Mutex::new(()),
            metadata_cache: RwLock::default(),
        };
        client.reload_lockfile();
        client.load_disk_index();
        client
    }

    fn fetch_url_curl(
        &self,
        url: &str,
        connect_timeout_secs: u64,
        max_time_secs: u64,
    ) -> Option<String> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return None;
        }
        let _guard = self.curl.lock();
        let output = crate::process::run(
            Command::new("curl").args([
                "-fsSL",
                "-A",
                "pesto",
                "--connect-timeout",
                &connect_timeout_secs.to_string(),
                "--max-time",
                &max_time_secs.to_string(),
                url,
            ]),
            None,
            Duration::from_secs(max_time_secs + 1),
            32 * 1024 * 1024,
            || self.stopped.load(std::sync::atomic::Ordering::Relaxed),
        )
        .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn shutdown(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Wait for the process runner to reap the current curl, if any.
        drop(self.curl.lock());
    }

    pub fn network_enabled(&self) -> bool {
        self.network_enabled
    }

    fn reload_lockfile(&self) {
        let mut info = self
            .workspace
            .join("MODULE.bazel.lock")
            .pipe_read_to_string()
            .and_then(|contents| parse_lockfile(&contents).ok())
            .unwrap_or_default();

        if let Some(rc_contents) = self.workspace.join(".bazelrc").pipe_read_to_string() {
            let rc_registries = parse_bazelrc_registries(&rc_contents);
            if !rc_registries.is_empty() {
                let mut merged = Vec::new();
                let mut seen = HashSet::new();
                for reg in rc_registries.into_iter().chain(info.registries) {
                    if seen.insert(reg.clone()) {
                        merged.push(reg);
                    }
                }
                info.registries = merged;
            }
        } else if info.registries.is_empty() {
            info.registries.push(DEFAULT_BCR_URL.to_string());
        }

        if info.registries.is_empty() {
            info.registries.push(DEFAULT_BCR_URL.to_string());
        }

        *self.lockfile.write() = info;
    }

    fn load_disk_index(&self) {
        let path = self.cache_dir.join("index.json");
        let is_fresh = is_file_fresh(&path, INDEX_CACHE_TTL);
        let Ok(contents) = fs::read_to_string(path) else {
            return;
        };
        if let Ok(names) = serde_json::from_str::<Vec<String>>(&contents)
            && !names.is_empty()
        {
            let mut state = self.module_index.write();
            state.modules = names;
            if is_fresh {
                state.remote_fetched_at = Some(Instant::now());
            }
        }
    }

    fn save_disk_index(&self, names: &[String]) {
        if fs::create_dir_all(&self.cache_dir).is_ok()
            && let Ok(json) = serde_json::to_string(names)
        {
            let _ = fs::write(self.cache_dir.join("index.json"), json);
        }
    }

    pub fn refresh_local_state(&self, bazel_client: Option<&dyn BazelClient>) {
        self.reload_lockfile();
        if let Some(client) = bazel_client
            && let Ok(bytes) = client.mod_graph()
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(graph) = parse_mod_graph_json(text)
        {
            *self.mod_graph.write() = graph;
        }
    }

    pub fn refresh_module_index(&self) -> Vec<String> {
        let _guard = self.index_fetch_lock.lock();

        let (mut remote_fetched_at, mut last_attempt_at, existing_modules) = {
            let state = self.module_index.read();
            (
                state.remote_fetched_at,
                state.last_attempt_at,
                state.modules.clone(),
            )
        };

        // Always preserve previously loaded BCR modules so subsequent refreshes never clobber them.
        let mut names: HashSet<String> = existing_modules.into_iter().collect();
        for &m in POPULAR_BCR_MODULES {
            names.insert(m.to_string());
        }
        let registries = {
            let lock = self.lockfile.read();
            for name in lock.known_modules.keys() {
                names.insert(name.clone());
            }
            lock.registries.clone()
        };
        for name in self.mod_graph.read().keys() {
            names.insert(name.clone());
        }

        // Scan any local file:// registries directly.
        for reg in &registries {
            if let Some(dir) = reg.strip_prefix("file://")
                && let Ok(entries) = fs::read_dir(Path::new(dir).join("modules"))
            {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && is_valid_module_name(name)
                    {
                        names.insert(name.to_string());
                    }
                }
            }
        }

        let need_fetch = self.network_enabled
            && remote_fetched_at.is_none_or(|ts| ts.elapsed() >= INDEX_CACHE_TTL)
            && last_attempt_at.is_none_or(|ts| ts.elapsed() >= INDEX_RETRY_BACKOFF);

        if need_fetch {
            // Check if another process already populated a fresh disk index.
            let disk_path = self.cache_dir.join("index.json");
            let loaded_fresh_disk = is_file_fresh(&disk_path, INDEX_CACHE_TTL)
                && fs::read_to_string(&disk_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                    .filter(|v| !v.is_empty())
                    .inspect(|disk_names| {
                        for name in disk_names {
                            names.insert(name.clone());
                        }
                        remote_fetched_at = Some(Instant::now());
                    })
                    .is_some();

            if !loaded_fresh_disk {
                last_attempt_at = Some(Instant::now());
                if let Some(body) = self.fetch_url_curl(BCR_GITHUB_TREE_URL, 3, 10)
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&body)
                    && let Some(tree) = val.get("tree").and_then(|v| v.as_array())
                {
                    let mut remote_names = Vec::new();
                    for item in tree {
                        if item.get("type").and_then(|v| v.as_str()) == Some("tree")
                            && let Some(path) = item.get("path").and_then(|v| v.as_str())
                            && is_valid_module_name(path)
                        {
                            names.insert(path.to_string());
                            remote_names.push(path.to_string());
                        }
                    }
                    if !remote_names.is_empty() {
                        remote_names.sort();
                        self.save_disk_index(&remote_names);
                        remote_fetched_at = Some(Instant::now());
                    }
                }
            }
        }

        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        let mut state = self.module_index.write();
        state.modules.clone_from(&sorted);
        state.remote_fetched_at = remote_fetched_at;
        state.last_attempt_at = last_attempt_at;
        sorted
    }

    pub fn list_modules(&self) -> Vec<String> {
        let should_fetch = if self.network_enabled {
            let state = self.module_index.read();
            state.remote_fetched_at.is_none()
                && state
                    .last_attempt_at
                    .is_none_or(|ts| ts.elapsed() >= INDEX_RETRY_BACKOFF)
        } else {
            false
        };
        if should_fetch {
            self.refresh_module_index();
        }
        self.cached_modules()
    }

    /// Safe to use on the interactive path. Never opens a file or starts curl.
    pub fn cached_modules(&self) -> Vec<String> {
        let mut names = HashSet::new();
        for &m in POPULAR_BCR_MODULES {
            names.insert(m.to_string());
        }
        for name in &self.module_index.read().modules {
            names.insert(name.clone());
        }
        for name in self.lockfile.read().known_modules.keys() {
            names.insert(name.clone());
        }
        for name in self.mod_graph.read().keys() {
            names.insert(name.clone());
        }
        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        sorted
    }

    fn lockfile_fallback_metadata(&self, name: &str) -> Option<ModuleMetadata> {
        let lock = self.lockfile.read();
        let versions = lock.known_modules.get(name)?.clone();
        let prefix = format!("{name}@");
        let mut yanked_versions = HashMap::new();
        for (k, reason) in &lock.selected_yanked_versions {
            if let Some(ver) = k.strip_prefix(&prefix) {
                yanked_versions.insert(ver.to_string(), reason.clone());
            }
        }
        Some(ModuleMetadata {
            name: name.to_string(),
            homepage: None,
            repository: Vec::new(),
            versions,
            yanked_versions,
        })
    }

    fn read_disk_metadata(&self, name: &str) -> Option<ModuleMetadata> {
        let path = self.cache_dir.join("modules").join(format!("{name}.json"));
        if !is_file_fresh(&path, METADATA_DISK_TTL) {
            return None;
        }
        let contents = fs::read_to_string(path).ok()?;
        serde_json::from_str(&contents).ok()
    }

    fn write_disk_metadata(&self, meta: &ModuleMetadata) {
        let dir = self.cache_dir.join("modules");
        if fs::create_dir_all(&dir).is_ok()
            && let Ok(json) = serde_json::to_string(meta)
        {
            let _ = fs::write(dir.join(format!("{}.json", meta.name)), json);
        }
    }

    fn merge_lockfile_yanked(&self, name: &str, mut meta: ModuleMetadata) -> ModuleMetadata {
        let prefix = format!("{name}@");
        let lock = self.lockfile.read();
        for (k, reason) in &lock.selected_yanked_versions {
            if let Some(ver) = k.strip_prefix(&prefix) {
                meta.yanked_versions
                    .entry(ver.to_string())
                    .or_insert_with(|| reason.clone());
            }
        }
        meta
    }

    /// Return the best in-memory data (including lockfile fallback) and
    /// whether a background lookup is needed. A recent miss also counts as fresh.
    pub fn cached_module_metadata(&self, name: &str) -> (Option<ModuleMetadata>, bool) {
        if !is_valid_module_name(name) {
            return (None, false);
        }
        let cached = self.metadata_cache.read().get(name).cloned();
        let stale = cached.as_ref().is_none_or(|(ts, value)| {
            let ttl = if value.is_some() {
                METADATA_MEM_OK_TTL
            } else {
                METADATA_MEM_MISS_TTL
            };
            ts.elapsed() >= ttl
        });
        let value = cached
            .and_then(|(_, data)| data)
            .map(|meta| self.merge_lockfile_yanked(name, meta))
            .or_else(|| self.lockfile_fallback_metadata(name));
        (value, stale)
    }

    pub fn module_metadata(&self, name: &str, allow_network: bool) -> Option<ModuleMetadata> {
        let (value, stale) = self.cached_module_metadata(name);
        if !stale {
            return value;
        }

        // Check disk cache next.
        if let Some(meta) = self.read_disk_metadata(name) {
            self.metadata_cache
                .write()
                .insert(name.to_string(), (Instant::now(), Some(meta.clone())));
            return Some(self.merge_lockfile_yanked(name, meta));
        }

        let mut registries = self.lockfile.read().registries.clone();
        if !registries.iter().any(|r| r == DEFAULT_BCR_URL) {
            registries.push(DEFAULT_BCR_URL.to_string());
        }

        // Always allow local file:// registries even if allow_network is false.
        for reg in &registries {
            if let Some(dir) = reg.strip_prefix("file://") {
                let meta_path = Path::new(dir)
                    .join("modules")
                    .join(name)
                    .join("metadata.json");
                if let Ok(contents) = fs::read_to_string(meta_path)
                    && let Ok(meta) = parse_bcr_metadata_json(name, &contents)
                {
                    self.metadata_cache
                        .write()
                        .insert(name.to_string(), (Instant::now(), Some(meta.clone())));
                    return Some(self.merge_lockfile_yanked(name, meta));
                }
            }
        }

        if allow_network && self.network_enabled {
            for reg in &registries {
                if reg.starts_with("file://") {
                    continue;
                }
                let url = format!("{}/modules/{name}/metadata.json", reg.trim_end_matches('/'));
                if let Some(body) = self.fetch_url_curl(&url, 2, 4)
                    && let Ok(meta) = parse_bcr_metadata_json(name, &body)
                {
                    self.write_disk_metadata(&meta);
                    self.metadata_cache
                        .write()
                        .insert(name.to_string(), (Instant::now(), Some(meta.clone())));
                    return Some(self.merge_lockfile_yanked(name, meta));
                }
            }
        }
        // A full lookup (including local-only mode) should suppress repeated
        // misses. A disk-only probe must not block a later network lookup.
        if allow_network {
            self.metadata_cache
                .write()
                .insert(name.to_string(), (Instant::now(), None));
        }

        self.lockfile_fallback_metadata(name)
    }

    pub fn resolved_version(&self, name: &str) -> Option<ResolvedModuleVersion> {
        if let Some(info) = self.mod_graph.read().get(name) {
            return Some(info.clone());
        }
        self.lockfile
            .read()
            .resolved_versions
            .get(name)
            .map(|version| ResolvedModuleVersion {
                version: version.clone(),
                is_direct: false,
                required_by: Vec::new(),
            })
    }

    pub fn extension_generated_repos(&self, bzl_file: &str, ext_name: &str) -> Vec<String> {
        let lock = self.lockfile.read();
        let norm_key = normalize_extension_key(bzl_file, ext_name);
        if let Some(repos) = lock.extension_repos.get(&norm_key) {
            return repos.clone();
        }
        if let Some((_, rest)) = bzl_file.split_once("//") {
            let suffix = format!("{rest}%{ext_name}");
            if let Some(repos) = lock.extension_repos.get(&suffix) {
                return repos.clone();
            }
        }
        Vec::new()
    }

    pub fn extension_generated_repo_specs(
        &self,
        bzl_file: &str,
        ext_name: &str,
    ) -> Vec<GeneratedRepoSpec> {
        let lock = self.lockfile.read();
        let norm_key = normalize_extension_key(bzl_file, ext_name);
        if let Some(specs) = lock.extension_repo_specs.get(&norm_key) {
            return specs.clone();
        }
        if let Some((_, rest)) = bzl_file.split_once("//") {
            let suffix = format!("{rest}%{ext_name}");
            if let Some(specs) = lock.extension_repo_specs.get(&suffix) {
                return specs.clone();
            }
        }
        Vec::new()
    }
}

trait PipeRead {
    fn pipe_read_to_string(&self) -> Option<String>;
}

impl PipeRead for Path {
    fn pipe_read_to_string(&self) -> Option<String> {
        fs::read_to_string(self).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compare_bzlmod_versions() {
        assert_eq!(compare_bzlmod_versions("", "0.0.1"), Ordering::Less);
        assert_eq!(compare_bzlmod_versions("", ""), Ordering::Equal);
        assert_eq!(compare_bzlmod_versions("1.2.3", "1.2.3"), Ordering::Equal);
        assert_eq!(compare_bzlmod_versions("1.2.9", "1.2.10"), Ordering::Less);
        assert_eq!(
            compare_bzlmod_versions("1.2.3", "1.2.3.bcr.1"),
            Ordering::Less
        );
        assert_eq!(
            compare_bzlmod_versions("1.2.3-rc.1", "1.2.3"),
            Ordering::Less
        );
        assert_eq!(
            compare_bzlmod_versions("1.2.3-alpha.1", "1.2.3-alpha.2"),
            Ordering::Less
        );
        assert_eq!(
            compare_bzlmod_versions("1.2.3-beta.1", "1.2.3-alpha.9"),
            Ordering::Greater
        );
        assert_eq!(
            compare_bzlmod_versions("1.2.3-1", "1.2.3-alpha"),
            Ordering::Less
        );
    }

    #[test]
    fn test_parse_bcr_metadata_and_latest() {
        let json = r#"{
            "homepage": "https://github.com/bazelbuild/rules_rust",
            "repository": ["github:bazelbuild/rules_rust"],
            "versions": ["0.50.0", "0.76.0", "0.77.0-rc.1", "0.75.0", "0.76.0"],
            "yanked_versions": {
                "0.75.0": "broken toolchain"
            }
        }"#;
        let meta = parse_bcr_metadata_json("rules_rust", json).unwrap();
        assert_eq!(
            meta.versions,
            vec!["0.77.0-rc.1", "0.76.0", "0.75.0", "0.50.0"]
        );
        assert_eq!(meta.latest_non_yanked_version(), Some("0.76.0"));
        assert_eq!(meta.yank_reason("0.75.0"), Some("broken toolchain"));
        assert!(meta.contains_version("0.50.0"));
        assert!(!meta.contains_version("0.1.0"));
    }

    #[test]
    fn test_parse_lockfile() {
        let lock = r#"{
            "lockFileVersion": 28,
            "registryFileHashes": {
                "https://bcr.bazel.build/bazel_registry.json": "abc",
                "https://bcr.bazel.build/modules/bazel_skylib/1.8.2/MODULE.bazel": "def",
                "https://bcr.bazel.build/modules/bazel_skylib/1.9.2/MODULE.bazel": "ghi",
                "https://bcr.bazel.build/modules/bazel_skylib/1.9.2/source.json": "jkl"
            },
            "selectedYankedVersions": {
                "bazel_skylib@1.8.2": "use 1.9.2"
            },
            "moduleExtensions": {
                "@@rules_rust+//rust:extensions.bzl%rust": {
                    "general": {
                        "generatedRepoSpecs": {
                            "rust_toolchains": {
                                "repoRuleId": "@@rules_rust+//rust:repositories.bzl%rust_toolchain_repository"
                            },
                            "rust_host_tools": {}
                        }
                    }
                }
            }
        }"#;
        let info = parse_lockfile(lock).unwrap();
        assert_eq!(info.registries, vec!["https://bcr.bazel.build"]);
        assert_eq!(
            info.known_modules.get("bazel_skylib").unwrap(),
            &vec!["1.9.2", "1.8.2"]
        );
        assert_eq!(
            info.resolved_versions
                .get("bazel_skylib")
                .map(String::as_str),
            Some("1.9.2")
        );
        assert_eq!(
            info.selected_yanked_versions
                .get("bazel_skylib@1.8.2")
                .map(String::as_str),
            Some("use 1.9.2")
        );
        assert_eq!(
            info.extension_repos
                .get("rules_rust//rust:extensions.bzl%rust")
                .unwrap(),
            &vec!["rust_host_tools", "rust_toolchains"]
        );
        let specs = info
            .extension_repo_specs
            .get("rules_rust//rust:extensions.bzl%rust")
            .unwrap();
        assert_eq!(specs[0].name, "rust_host_tools");
        assert_eq!(specs[0].repo_rule_id, None);
        assert_eq!(specs[1].name, "rust_toolchains");
        assert_eq!(
            specs[1].repo_rule_id.as_deref(),
            Some("@@rules_rust+//rust:repositories.bzl%rust_toolchain_repository")
        );
    }

    #[test]
    fn test_parse_mod_graph_json() {
        let graph = r#"{
            "key": "<root>",
            "name": "my_repo",
            "version": "",
            "dependencies": [
                {
                    "key": "rules_rust@0.76.0",
                    "name": "rules_rust",
                    "version": "0.76.0",
                    "dependencies": [
                        {
                            "key": "bazel_skylib@1.9.2",
                            "name": "bazel_skylib",
                            "version": "1.9.2",
                            "dependencies": []
                        }
                    ]
                },
                {
                    "key": "bazel_skylib@1.9.2",
                    "name": "bazel_skylib",
                    "version": "1.9.2",
                    "unexpanded": true
                }
            ]
        }"#;
        let resolved = parse_mod_graph_json(graph).unwrap();
        let rr = resolved.get("rules_rust").unwrap();
        assert_eq!(rr.version, "0.76.0");
        assert!(rr.is_direct);
        let skylib = resolved.get("bazel_skylib").unwrap();
        assert_eq!(skylib.version, "1.9.2");
        assert!(skylib.is_direct);
        assert_eq!(skylib.required_by, vec!["rules_rust@0.76.0"]);
    }

    #[test]
    fn test_local_file_registry_fetch() {
        let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pesto_bcr_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ws = root.join("ws");
        let reg = root.join("reg");
        let cache = root.join("cache");
        fs::create_dir_all(ws.clone()).unwrap();
        fs::create_dir_all(reg.join("modules/my_mod")).unwrap();
        fs::write(
            reg.join("modules/my_mod/metadata.json"),
            r#"{"versions":["1.0.0","1.2.0"],"yanked_versions":{}}"#,
        )
        .unwrap();
        fs::write(
            ws.join("MODULE.bazel.lock"),
            format!(
                r#"{{"registryFileHashes":{{"file://{}/bazel_registry.json":"abc"}}}}"#,
                reg.display()
            ),
        )
        .unwrap();

        let client = BcrClient::with_cache_dir(ws, cache, false);
        client.refresh_module_index();
        let meta = client.module_metadata("my_mod", false).unwrap();
        assert_eq!(meta.versions, vec!["1.2.0", "1.0.0"]);
        assert!(client.list_modules().contains(&"my_mod".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_refresh_module_index_preserves_disk_index() {
        let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pesto_bcr_preserve_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ws = root.join("ws");
        let cache = root.join("cache");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("index.json"), r#"["custom_pkg","nasm"]"#).unwrap();

        let client_offline = BcrClient::with_cache_dir(ws.clone(), cache.clone(), false);
        client_offline.refresh_module_index();
        client_offline.refresh_module_index();
        let mods_offline = client_offline.list_modules();
        assert!(mods_offline.contains(&"nasm".to_string()));
        assert!(mods_offline.contains(&"custom_pkg".to_string()));

        let client_online = BcrClient::with_cache_dir(ws, cache, true);
        client_online.refresh_module_index();
        client_online.refresh_module_index();
        let mods_online = client_online.list_modules();
        assert!(mods_online.contains(&"nasm".to_string()));
        assert!(mods_online.contains(&"custom_pkg".to_string()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_parse_bazelrc_registries() {
        let rc = r#"
# comment
build --registry=file:///tmp/my-reg/
common --registry https://registry.example.com
build --foo=bar
"#;
        assert_eq!(
            parse_bazelrc_registries(rc),
            vec!["file:///tmp/my-reg", "https://registry.example.com"]
        );
    }
}
