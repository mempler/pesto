use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::str;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::bail;
use parking_lot::Mutex;
use parking_lot::RwLock;
use serde_json::Deserializer;

const DEFAULT_WORKSPACE_NAMES: &[&str] = &["__main__", "_main"];

#[derive(Debug, Default)]
pub struct BazelInfo {
    pub output_base: PathBuf,
    pub release: String,
    pub starlark_semantics: String,
    pub workspace: PathBuf,
    pub workspace_name: Option<String>,
}

pub trait BazelClient: Send + Sync + 'static {
    fn build_language(&self) -> anyhow::Result<Vec<u8>>;
    fn info(&self) -> anyhow::Result<BazelInfo>;
    fn resolve_repo_from_mapping(
        &self,
        apparent_repo: &str,
        from_repo: &str,
    ) -> anyhow::Result<Option<String>>;
    fn clear_repo_mappings(&self);
    fn null_query_external_repo_targets(&self, repo: &str) -> anyhow::Result<()>;
    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>>;
    fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>>;
    fn query_package_targets(&self, _packages: &[String]) -> anyhow::Result<Vec<String>> {
        bail!("package queries unavailable")
    }
    fn fetch_repo(&self, repo: &str) -> anyhow::Result<()>;
    fn fetch_repos(&self, repos: &[String]) -> Vec<String> {
        let mut failed = Vec::new();
        for repo in repos {
            if self.fetch_repo(repo).is_err() {
                failed.push(repo.clone());
            }
        }
        failed
    }
    fn dump_repo_mapping(&self, repo: &str) -> anyhow::Result<HashMap<String, String>>;
    fn dump_repo_mappings(
        &self,
        repos: &[&str],
    ) -> anyhow::Result<HashMap<String, HashMap<String, String>>> {
        let mut results = HashMap::with_capacity(repos.len());
        for &repo in repos {
            results.insert(repo.to_string(), self.dump_repo_mapping(repo)?);
        }
        Ok(results)
    }
    fn prefetch_repo_mappings(&self, _repos: &[String]) {}
    fn mod_graph(&self) -> anyhow::Result<Vec<u8>>;
    fn flags_as_proto(&self) -> anyhow::Result<Vec<u8>> {
        Ok(Vec::new())
    }
    fn shutdown(&self) {}

    fn for_workspace(&self, root: &Path) -> Option<Arc<dyn BazelClient>> {
        Some(Arc::new(BazelCLI::with_working_dir(
            self.executable()?,
            root,
        )))
    }

    fn executable(&self) -> Option<&Path> {
        None
    }
}

const REPO_MAPPING_PREFETCH_CHUNK_SIZE: usize = 64;

fn parse_repo_mappings_stream(
    repos: &[&str],
    json: &str,
) -> anyhow::Result<HashMap<String, HashMap<String, String>>> {
    let mut deserializer = Deserializer::from_str(json).into_iter::<HashMap<String, String>>();
    let mut result = HashMap::with_capacity(repos.len());
    for &repo in repos {
        let mapping = deserializer
            .next()
            .ok_or_else(|| anyhow!("missing repo mapping for repository: {repo:?}"))??;
        result.insert(repo.to_string(), mapping);
    }
    Ok(result)
}

/// One admission lane per server, shared by its nested workspaces. This
/// also serializes roots which happen to use the same Bazel output base.
#[derive(Default)]
struct CommandLane {
    active: Mutex<()>,
    cancelled: AtomicBool,
}

pub struct BazelCLI {
    startup_args: Vec<String>,
    lane: Arc<CommandLane>,
    mapping_epoch: AtomicU64,
    mapping_read: Mutex<()>,
    local_only: bool,
    executable: PathBuf,
    working_dir: Option<PathBuf>,
    repo_mappings: RwLock<HashMap<String, HashMap<String, String>>>,
}

impl BazelCLI {
    pub fn new(executable: impl AsRef<Path>) -> Self {
        Self {
            executable: executable.as_ref().to_path_buf(),
            ..Default::default()
        }
    }

    pub fn with_working_dir(executable: impl AsRef<Path>, working_dir: impl AsRef<Path>) -> Self {
        Self {
            executable: executable.as_ref().to_path_buf(),
            working_dir: Some(working_dir.as_ref().to_path_buf()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_startup_args(mut self, args: &[String]) -> Self {
        args.clone_into(&mut self.startup_args);
        self
    }

    pub fn local_only() -> Self {
        Self {
            local_only: true,
            ..Self::default()
        }
    }

    fn read_repo_mappings(
        &self,
        repos: &[&str],
    ) -> anyhow::Result<HashMap<String, HashMap<String, String>>> {
        let args = ["mod", "dump_repo_mapping"]
            .into_iter()
            .chain(repos.iter().copied());
        let output = self.run_command(args)?;
        parse_repo_mappings_stream(repos, str::from_utf8(&output)?)
    }

    fn check_mapping_epoch(&self, epoch: u64) -> anyhow::Result<()> {
        if self.mapping_epoch.load(Ordering::Acquire) != epoch {
            bail!("Bazel configuration changed while resolving repository mappings");
        }
        Ok(())
    }

    fn run_command<I, S>(&self, args: I) -> anyhow::Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        if self.local_only {
            bail!("Bazel is disabled in local-only mode");
        }
        let _admitted = self.lane.active.lock();
        if self.lane.cancelled.load(Ordering::Acquire) {
            bail!("Bazel workspace closed");
        }
        let mut cmd = Command::new(&self.executable);
        if let Some(dir) = &self.working_dir {
            cmd.current_dir(dir);
        }
        let output = crate::process::run(
            cmd.args(&self.startup_args).args(args),
            None,
            Duration::from_secs(120),
            64 * 1024 * 1024,
            || self.lane.cancelled.load(Ordering::Acquire),
        )?;
        if !output.status.success() {
            bail!(
                "failed to run Bazel command with exit status {}, stderr={:?}",
                output.status,
                str::from_utf8(&output.stderr)?,
            );
        }
        Ok(output.stdout)
    }
}

impl BazelClient for BazelCLI {
    fn build_language(&self) -> anyhow::Result<Vec<u8>> {
        self.run_command(["info", "build-language"])
    }

    fn info(&self) -> anyhow::Result<BazelInfo> {
        let output = match self.run_command([
            "info",
            "execution_root",
            "output_base",
            "release",
            "starlark-semantics",
            "workspace",
        ]) {
            Ok(stdout) => String::from_utf8(stdout)?,
            Err(err) if err.to_string().contains("at most one key") => {
                let mut combined = String::from_utf8(self.run_command(["info"])?)?;
                let semantics =
                    String::from_utf8(self.run_command(["info", "starlark-semantics"])?)?;
                if !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str("starlark-semantics: ");
                combined.push_str(semantics.trim());
                combined.push('\n');
                combined
            }
            Err(err) => return Err(err),
        };
        let mut output_base = None;
        let mut release = None;
        let mut starlark_semantics = None;
        let mut workspace = None;
        let mut workspace_name = None;
        for line in output.lines() {
            let Some((key, value)) = line.split_once(": ") else {
                continue;
            };
            match key {
                "execution_root" => {
                    // Taken from https://github.com/cameron-martin/bazel-lsp/blob/92644f21aca7cfbba332c67ac1aa9cf43765e021/src/workspace.rs#L24.
                    workspace_name = PathBuf::from(value).file_name().and_then(|file_name| {
                        match file_name.to_string_lossy().to_string() {
                            name if DEFAULT_WORKSPACE_NAMES.contains(&name.as_str()) => None,
                            name => Some(name),
                        }
                    });
                }
                "output_base" => output_base = Some(value),
                "release" => release = Some(value),
                "starlark-semantics" => starlark_semantics = Some(value),
                "workspace" => workspace = Some(value),
                _ => {}
            }
        }

        Ok(BazelInfo {
            output_base: output_base
                .ok_or_else(|| anyhow!("failed to determine output_base from `bazel info`"))?
                .into(),
            release: release
                .ok_or_else(|| anyhow!("failed to determine release from `bazel info`"))?
                .into(),
            starlark_semantics: starlark_semantics
                .ok_or_else(|| anyhow!("failed to determine starlark-semantics from `bazel info`"))?
                .into(),
            workspace: workspace
                .ok_or_else(|| anyhow!("failed to determine workspace from `bazel info`"))?
                .into(),
            workspace_name,
        })
    }

    fn resolve_repo_from_mapping(
        &self,
        apparent_repo: &str,
        from_repo: &str,
    ) -> anyhow::Result<Option<String>> {
        let epoch = self.mapping_epoch.load(Ordering::Acquire);
        if let Ok(mapping) = self.dump_repo_mapping(from_repo) {
            Ok(mapping.get(apparent_repo).cloned())
        } else {
            // Cache empty mapping so repeated lookups for an unresolvable repo do not re-spawn Bazel.
            let mut mappings = self.repo_mappings.write();
            if epoch == self.mapping_epoch.load(Ordering::Acquire) {
                mappings.entry(from_repo.to_owned()).or_default();
            }
            Ok(None)
        }
    }

    fn clear_repo_mappings(&self) {
        let mut mappings = self.repo_mappings.write();
        self.mapping_epoch.fetch_add(1, Ordering::AcqRel);
        mappings.clear();
    }

    fn null_query_external_repo_targets(&self, repo: &str) -> anyhow::Result<()> {
        self.run_command(["query", "--keep_going", &format!("@@{repo}//...")])?;
        Ok(())
    }

    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
        let epoch = self.mapping_epoch.load(Ordering::Acquire);
        if let Ok(mapping) = self.dump_repo_mapping(from_repo) {
            Ok(mapping.keys().cloned().collect())
        } else {
            // Cache empty mapping so repeated lookups for an unresolvable repo do not re-spawn Bazel.
            let mut mappings = self.repo_mappings.write();
            if epoch == self.mapping_epoch.load(Ordering::Acquire) {
                mappings.entry(from_repo.to_owned()).or_default();
            }
            Ok(Vec::new())
        }
    }

    fn query_package_targets(&self, packages: &[String]) -> anyhow::Result<Vec<String>> {
        // Package paths come from the filesystem. Quote each target pattern as
        // a single query word and reject characters that could end that word.
        let mut targets = Vec::new();
        for batch in packages.chunks(64) {
            let mut patterns = Vec::new();
            for pkg in batch {
                if pkg.contains(['"', '\\', ':', '*', '\n', '\r'])
                    || pkg.split('/').any(|p| matches!(p, ".." | "..."))
                {
                    bail!("invalid package name {pkg:?}");
                }
                patterns.push(format!("\"//{pkg}:*\""));
            }
            let expr = format!("kind('.* rule', set({}))", patterns.join(" "));
            let output = self.run_command(["query", &expr])?;
            targets.extend(str::from_utf8(&output)?.lines().map(ToOwned::to_owned));
        }
        Ok(targets)
    }

    fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>> {
        let output = self.run_command(["query", "kind('.* rule', ...)"])?;
        let targets = str::from_utf8(&output)?
            .lines()
            .map(ToString::to_string)
            .collect();
        Ok(targets)
    }

    fn fetch_repo(&self, repo: &str) -> anyhow::Result<()> {
        self.run_command(["fetch", "--repo", &format!("@@{repo}")])?;
        Ok(())
    }

    fn fetch_repos(&self, repos: &[String]) -> Vec<String> {
        if repos.is_empty() {
            return Vec::new();
        }
        if repos.len() == 1 {
            return match self.fetch_repo(&repos[0]) {
                Ok(()) => Vec::new(),
                Err(_) => vec![repos[0].clone()],
            };
        }

        let mut args = Vec::with_capacity(1 + repos.len());
        args.push("fetch".to_string());
        for repo in repos {
            args.push(format!("--repo=@@{repo}"));
        }
        if self.run_command(&args).is_ok() {
            return Vec::new();
        }

        // Fall back to per-repo fetches so valid repos still materialize.
        let mut failed = Vec::new();
        for repo in repos {
            if self.fetch_repo(repo).is_err() {
                failed.push(repo.clone());
            }
        }
        failed
    }

    fn dump_repo_mapping(&self, repo: &str) -> anyhow::Result<HashMap<String, String>> {
        self.dump_repo_mappings(&[repo])?
            .remove(repo)
            .ok_or_else(|| anyhow!("missing repo mapping for repository: {repo:?}"))
    }

    fn dump_repo_mappings(
        &self,
        repos: &[&str],
    ) -> anyhow::Result<HashMap<String, HashMap<String, String>>> {
        let mut results = HashMap::with_capacity(repos.len());
        let _reader = self.mapping_read.lock();
        let epoch = self.mapping_epoch.load(Ordering::Acquire);
        let mut seen = HashSet::with_capacity(repos.len());
        let mut uncached = Vec::new();
        {
            let mappings = self.repo_mappings.read();
            for &repo in repos {
                if !seen.insert(repo) {
                    continue;
                }
                if let Some(cached) = mappings.get(repo) {
                    results.insert(repo.to_string(), cached.clone());
                } else {
                    uncached.push(repo);
                }
            }
        }

        if uncached.is_empty() {
            return Ok(results);
        }

        let parsed = match self.read_repo_mappings(&uncached) {
            Ok(parsed) => parsed,
            Err(error) if uncached.len() == 1 => {
                // Retrying one miss would issue the exact same command.
                self.check_mapping_epoch(epoch)?;
                return if results.is_empty() {
                    Err(error)
                } else {
                    Ok(results)
                };
            }
            Err(_) => {
                // One missing repository can fail the entire batch. Keep
                // successful lookups, but never retry obsolete requests.
                let mut partial = HashMap::new();
                for repo in uncached {
                    self.check_mapping_epoch(epoch)?;
                    if let Ok(mapping) = self.read_repo_mappings(&[repo]) {
                        partial.extend(mapping);
                    }
                }
                partial
            }
        };
        let mut mappings = self.repo_mappings.write();
        self.check_mapping_epoch(epoch)?;
        for (repo, mapping) in parsed {
            mappings.insert(repo.clone(), mapping.clone());
            results.insert(repo, mapping);
        }
        Ok(results)
    }

    fn prefetch_repo_mappings(&self, repos: &[String]) {
        let mut seen = HashSet::new();
        let uncached: Vec<&str> = {
            let mappings = self.repo_mappings.read();
            repos
                .iter()
                .map(String::as_str)
                .filter(|&repo| seen.insert(repo) && !mappings.contains_key(repo))
                .collect()
        };
        for chunk in uncached.chunks(REPO_MAPPING_PREFETCH_CHUNK_SIZE) {
            let _ = self.dump_repo_mappings(chunk);
        }
    }

    fn mod_graph(&self) -> anyhow::Result<Vec<u8>> {
        self.run_command(["mod", "graph", "--output=json"])
    }

    fn flags_as_proto(&self) -> anyhow::Result<Vec<u8>> {
        self.run_command(["help", "flags-as-proto"])
    }

    fn for_workspace(&self, root: &Path) -> Option<Arc<dyn BazelClient>> {
        Some(Arc::new(Self {
            lane: Arc::clone(&self.lane),
            startup_args: self.startup_args.clone(),
            ..Self::with_working_dir(self.executable()?, root)
        }))
    }

    fn shutdown(&self) {
        self.lane.cancelled.store(true, Ordering::Release);
        // Wait for the process owner to reap the active child before exit.
        drop(self.lane.active.lock());
    }

    fn executable(&self) -> Option<&Path> {
        (!self.local_only).then_some(&self.executable)
    }
}

impl Default for BazelCLI {
    fn default() -> Self {
        Self {
            lane: Arc::default(),
            startup_args: Vec::new(),
            mapping_epoch: AtomicU64::default(),
            mapping_read: Mutex::default(),
            local_only: false,
            executable: "bazel".into(),
            working_dir: None,
            repo_mappings: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mapping_fixture(name: &str, body: &str) -> (PathBuf, BazelCLI) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pesto-mapping-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let tool = root.join("bazel");
        fs::write(&tool, format!("#!/bin/sh\necho \"$*\" >> calls\n{body}\n")).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let cli = BazelCLI::with_working_dir(&tool, &root);
        (root, cli)
    }

    #[cfg(unix)]
    #[test]
    fn failed_single_mapping_miss_only_runs_once() {
        use std::fs;

        let (root, cli) = mapping_fixture("one-miss", "exit 1");
        cli.repo_mappings
            .write()
            .insert("hit".into(), HashMap::new());
        let maps = cli.dump_repo_mappings(&["hit", "miss", "miss"]).unwrap();
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(maps.contains_key("hit"));
        assert!(!maps.contains_key("miss"));
        assert_eq!(calls, "mod dump_repo_mapping miss\n");
    }

    #[cfg(unix)]
    #[test]
    fn failed_batch_fallback_reuses_successful_mappings() {
        use std::fs;

        let (root, cli) = mapping_fixture(
            "partial",
            r#"
if [ "$#" -gt 3 ] || [ "$3" = broken ]; then exit 1; fi
echo '{"dep":"dep+"}'
"#,
        );
        let maps = cli.dump_repo_mappings(&["ok", "broken"]).unwrap();
        assert_eq!(maps.len(), 1);
        assert_eq!(maps["ok"]["dep"], "dep+");
        assert_eq!(cli.dump_repo_mapping("ok").unwrap(), maps["ok"]);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(calls.lines().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn invalidation_rejects_stale_mapping_and_stops_batch_fallback() {
        use std::fs;
        use std::thread;
        use std::time::Instant;

        for case in ["single", "batch"] {
            let (root, cli) = mapping_fixture(
                case,
                r#"
while [ ! -f release ]; do sleep 0.01; done
if [ "$#" -gt 3 ]; then exit 1; fi
echo '{"dep":"old+"}'
"#,
            );
            let rejected = thread::scope(|scope| {
                let job = scope.spawn(|| match case {
                    "single" => cli.dump_repo_mapping("a").is_err(),
                    _ => cli.dump_repo_mappings(&["a", "b"]).is_err(),
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while !root.join("calls").exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                cli.clear_repo_mappings();
                fs::write(root.join("release"), "").unwrap();
                job.join().unwrap()
            });
            let calls = fs::read_to_string(root.join("calls")).unwrap();
            fs::remove_dir_all(root).unwrap();
            assert!(
                rejected,
                "{case} leaked results from a previous configuration"
            );
            assert_eq!(calls.lines().count(), 1, "{case} ran obsolete commands");
            assert!(cli.repo_mappings.read().is_empty());
        }
    }

    #[test]
    fn test_parse_repo_mappings_stream_single() {
        let parsed = parse_repo_mappings_stream(&[""], r#"{"rules_rust":"rules_rust+"}"#).unwrap();
        assert_eq!(
            parsed.get("").and_then(|m| m.get("rules_rust")),
            Some(&"rules_rust+".to_string())
        );
    }

    #[test]
    fn test_parse_repo_mappings_stream_multiple() {
        let json = r#"{"a":"a+"}
{"b":"b+","c":"c+"}
{}"#;
        let parsed = parse_repo_mappings_stream(&["", "a+", "b+"], json).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[""].get("a").map(String::as_str), Some("a+"));
        assert_eq!(parsed["a+"].get("b").map(String::as_str), Some("b+"));
        assert_eq!(parsed["a+"].get("c").map(String::as_str), Some("c+"));
        assert!(parsed["b+"].is_empty());
    }

    #[test]
    fn test_parse_repo_mappings_stream_empty() {
        let parsed = parse_repo_mappings_stream(&[], "").unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    fn test_parse_repo_mappings_stream_count_mismatch() {
        let err = parse_repo_mappings_stream(&["", "a+"], r#"{"a":"a+"}"#).unwrap_err();
        assert!(err.to_string().contains("missing repo mapping"));
    }

    #[test]
    fn test_repo_mappings_cache_hit_and_clear() {
        let cli = BazelCLI::new("/nonexistent/bazel");
        let mut root_map = HashMap::new();
        root_map.insert("foo".to_string(), "foo+".to_string());
        cli.repo_mappings.write().insert(String::new(), root_map);

        let dumped = cli.dump_repo_mapping("").unwrap();
        assert_eq!(dumped.get("foo").map(String::as_str), Some("foo+"));
        assert_eq!(
            cli.resolve_repo_from_mapping("foo", "").unwrap(),
            Some("foo+".to_string())
        );
        assert_eq!(cli.repo_mapping_keys("").unwrap(), vec!["foo".to_string()]);

        let batch = cli.dump_repo_mappings(&["", ""]).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[""].get("foo").map(String::as_str), Some("foo+"));

        cli.clear_repo_mappings();
        assert!(cli.repo_mappings.read().is_empty());
    }
}
