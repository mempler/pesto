use anyhow::anyhow;
use log::debug;
use log::info;
use log::warn;
use pesto_bazel::Builtins;
use pesto_bazel::bazel_flags::FlagCatalog;
use pesto_bazel::bazel_flags::decode_flags_as_proto;
use pesto_bazel::client::BazelClient;
use pesto_bazel::client::BazelInfo;

use crate::server::load_bazel_build_language;

/// Contains information about the current Bazel configuration as fetched from
/// various `bazel info` commands.
#[derive(Debug, Default)]
pub(crate) struct BazelContext {
    pub(crate) info: BazelInfo,
    pub(crate) rules: Builtins,
    pub(crate) bzlmod_enabled: bool,
    pub(crate) flag_catalog: FlagCatalog,
}

pub(crate) fn fetch_flag_catalog(client: &dyn BazelClient) -> FlagCatalog {
    match client.flags_as_proto() {
        Ok(bytes) if bytes.is_empty() => {
            debug!("`bazel help flags-as-proto` returned empty output");
            FlagCatalog::empty()
        }
        Ok(bytes) => match decode_flags_as_proto(&bytes) {
            Ok(catalog) => {
                info!(
                    "loaded {} Bazel flags across {} commands from `bazel help flags-as-proto`",
                    catalog.len(),
                    catalog.commands().len()
                );
                catalog
            }
            Err(err) => {
                warn!("failed to decode `bazel help flags-as-proto`: {err}");
                FlagCatalog::empty()
            }
        },
        Err(err) => {
            warn!("failed to run `bazel help flags-as-proto`: {err}");
            FlagCatalog::empty()
        }
    }
}

fn parse_bazel_major_version(release: &str) -> Option<u32> {
    let version = release.strip_prefix("release ")?;
    let major = version.split(['.', '-', ' ']).next()?;
    major.parse().ok()
}

pub(crate) fn is_bzlmod_enabled(release: &str, starlark_semantics: &str) -> bool {
    let major_version = parse_bazel_major_version(release);

    // Bazel 9+ removed WORKSPACE support, so Bzlmod is always enabled.
    if major_version.is_some_and(|major| major >= 9) {
        info!("Bazel 9 or later detected; bzlmod is always enabled");
        return true;
    }

    // Bzlmod is enabled by default for Bazel 7+ and development builds.
    let bzlmod_enabled_by_default =
        release.starts_with("development") || major_version.is_some_and(|major| major >= 7);

    if bzlmod_enabled_by_default {
        info!("Bazel 7 or later detected");
    }

    // Check starlark-semantics to determine whether bzlmod has been explicitly
    // enabled/disabled, e.g. in a .bazelrc file.
    if starlark_semantics.contains("enable_bzlmod=true") {
        info!("found enable_bzlmod=true in starlark semantics");
        true
    } else if starlark_semantics.contains("enable_bzlmod=false") {
        info!("found enable_bzlmod=false in starlark semantics");
        false
    } else {
        bzlmod_enabled_by_default
    }
}

impl BazelContext {
    /// Initial workspace identity available before the first Bazel process.
    pub(crate) fn local(start: std::path::PathBuf) -> anyhow::Result<Self> {
        let start = start.canonicalize().unwrap_or(start);
        let workspace = pesto_bazel::resolve_workspace(&start)?.map_or(start, |(root, _)| root);
        Ok(Self {
            info: BazelInfo {
                // An empty path would classify every source as external.
                output_base: workspace.join("bazel-out"),
                workspace,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    pub(crate) fn new(client: &dyn BazelClient) -> anyhow::Result<Self> {
        Self::new_inner(client, true)
    }

    pub(crate) fn new_without_flags(client: &dyn BazelClient) -> anyhow::Result<Self> {
        Self::new_inner(client, false)
    }

    fn new_inner(client: &dyn BazelClient, fetch_flags: bool) -> anyhow::Result<Self> {
        let info = client
            .info()
            .map_err(|err| anyhow!("failed to run `bazel info`: {err}"))?;

        info!("workspace root: {}", info.workspace.display());
        info!("workspace name: {:?}", info.workspace_name);
        info!("starlark-semantics: {:?}", info.starlark_semantics);

        // Check if bzlmod is enabled for the current workspace.
        let bzlmod_enabled = is_bzlmod_enabled(&info.release, &info.starlark_semantics);
        info!("bzlmod_enabled = {bzlmod_enabled}");

        // If bzlmod is enabled, we also need to check if the `bazel mod dump_repo_mapping` command is supported.
        if bzlmod_enabled {
            debug!("checking for `bazel mod dump_repo_mapping` capability");
            client
                .dump_repo_mapping("")
                .map_err(|err| anyhow!("failed to run `bazel mod dump_repo_mapping`: {err}"))?;
        }

        debug!("fetching builtin rules via `bazel info build-language`");
        let rules = load_bazel_build_language(client)
            .map_err(|err| anyhow!("failed to run `bazel info build-language`: {err}"))?;

        let flag_catalog = if fetch_flags {
            debug!("fetching Bazel flags via `bazel help flags-as-proto`");
            fetch_flag_catalog(client)
        } else {
            FlagCatalog::empty()
        };

        Ok(Self {
            info,
            rules,
            bzlmod_enabled,
            flag_catalog,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_bazel_major_version() {
        assert_eq!(parse_bazel_major_version("release 6.5.0"), Some(6));
        assert_eq!(parse_bazel_major_version("release 7.4.1"), Some(7));
        assert_eq!(parse_bazel_major_version("release 8.2.1"), Some(8));
        assert_eq!(parse_bazel_major_version("release 9.4.0"), Some(9));
        assert_eq!(parse_bazel_major_version("release 10.0.0-pre.1"), Some(10));
        assert_eq!(parse_bazel_major_version("development (@12345)"), None);
        assert_eq!(parse_bazel_major_version("unknown"), None);
    }

    #[test]
    fn test_is_bzlmod_enabled() {
        assert!(!is_bzlmod_enabled("release 6.5.0", ""));
        assert!(is_bzlmod_enabled("release 6.5.0", "enable_bzlmod=true"));
        assert!(is_bzlmod_enabled("release 7.4.1", ""));
        assert!(!is_bzlmod_enabled("release 7.4.1", "enable_bzlmod=false"));
        assert!(is_bzlmod_enabled("release 8.2.1", ""));
        assert!(!is_bzlmod_enabled("release 8.2.1", "enable_bzlmod=false"));
        assert!(is_bzlmod_enabled("release 9.4.0", ""));
        assert!(is_bzlmod_enabled("release 9.4.0", "enable_bzlmod=false"));
        assert!(is_bzlmod_enabled("release 10.0.0", ""));
        assert!(is_bzlmod_enabled("release 10.0.0", "enable_bzlmod=false"));
        assert!(is_bzlmod_enabled("development (@abc)", ""));
        assert!(!is_bzlmod_enabled(
            "development (@abc)",
            "enable_bzlmod=false"
        ));
    }
}
