use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::str;

use anyhow::anyhow;
use anyhow::bail;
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

pub struct BazelCLI {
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
            repo_mappings: Default::default(),
        }
    }

    fn run_command<I, S>(&self, args: I) -> anyhow::Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut cmd = Command::new(&self.executable);
        if let Some(dir) = &self.working_dir {
            cmd.current_dir(dir);
        }
        let output = cmd.args(args).output()?;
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
        if let Ok(mapping) = self.dump_repo_mapping(from_repo) {
            Ok(mapping.get(apparent_repo).cloned())
        } else {
            // Cache empty mapping so repeated lookups for an unresolvable repo do not re-spawn Bazel.
            self.repo_mappings
                .write()
                .insert(from_repo.to_string(), HashMap::new());
            Ok(None)
        }
    }

    fn clear_repo_mappings(&self) {
        self.repo_mappings.write().clear();
    }

    fn null_query_external_repo_targets(&self, repo: &str) -> anyhow::Result<()> {
        self.run_command(["query", "--keep_going", &format!("@@{repo}//...")])?;
        Ok(())
    }

    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
        if let Ok(mapping) = self.dump_repo_mapping(from_repo) {
            Ok(mapping.keys().cloned().collect())
        } else {
            // Cache empty mapping so repeated lookups for an unresolvable repo do not re-spawn Bazel.
            self.repo_mappings
                .write()
                .insert(from_repo.to_string(), HashMap::new());
            Ok(Vec::new())
        }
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
        if let Some(cached) = self.repo_mappings.read().get(repo).cloned() {
            return Ok(cached);
        }
        let output = self.run_command(["mod", "dump_repo_mapping", repo])?;
        let json = String::from_utf8(output)?;
        let mut parsed = parse_repo_mappings_stream(&[repo], &json)?;
        let mapping = parsed
            .remove(repo)
            .ok_or_else(|| anyhow!("missing repo mapping for repository: {repo:?}"))?;
        self.repo_mappings
            .write()
            .insert(repo.to_string(), mapping.clone());
        Ok(mapping)
    }

    fn dump_repo_mappings(
        &self,
        repos: &[&str],
    ) -> anyhow::Result<HashMap<String, HashMap<String, String>>> {
        let mut results = HashMap::with_capacity(repos.len());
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

        let mut args = Vec::with_capacity(2 + uncached.len());
        args.push("mod");
        args.push("dump_repo_mapping");
        args.extend(uncached.iter().copied());

        if let Ok(parsed) = self
            .run_command(&args)
            .and_then(|output| Ok(String::from_utf8(output)?))
            .and_then(|json| parse_repo_mappings_stream(&uncached, &json))
        {
            let mut mappings = self.repo_mappings.write();
            for (repo, mapping) in parsed {
                mappings.insert(repo.clone(), mapping.clone());
                results.insert(repo, mapping);
            }
            Ok(results)
        } else {
            for repo in uncached {
                if let Ok(mapping) = self.dump_repo_mapping(repo) {
                    results.insert(repo.to_string(), mapping);
                }
            }
            Ok(results)
        }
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

    fn executable(&self) -> Option<&Path> {
        Some(&self.executable)
    }
}

impl Default for BazelCLI {
    fn default() -> Self {
        Self {
            executable: "bazel".into(),
            working_dir: None,
            repo_mappings: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
