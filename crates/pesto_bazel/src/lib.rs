use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use prost::Message;

pub use crate::builtin::Builtins;
pub use crate::label::Label;
pub use crate::label::ParseError;

pub mod attr;
pub mod bazel_flags;
pub mod bazeliskrc;
pub mod bazelrc;
pub mod build_language;
pub mod bzlmod;
pub mod client;
pub mod debug_client;
pub mod env;
pub mod label;
pub mod process;

#[cfg(bazel)]
pub mod builtin {
    pub use builtin_proto::builtin::*;
}

#[cfg(not(bazel))]
#[allow(
    warnings,
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::empty_structs_with_brackets
)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtin.rs"));
}

#[cfg(bazel)]
pub mod build {
    pub use build_proto::blaze_query::*;
}

#[cfg(not(bazel))]
#[allow(
    warnings,
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::empty_structs_with_brackets
)]
pub mod build {
    include!(concat!(env!("OUT_DIR"), "/blaze_query.rs"));
}

#[cfg(bazel)]
pub mod starlark_debugging {
    pub use starlark_debugging_proto::starlark_debugging::*;
}

#[cfg(not(bazel))]
#[allow(
    warnings,
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::empty_structs_with_brackets
)]
pub mod starlark_debugging {
    include!(concat!(env!("OUT_DIR"), "/starlark_debugging.rs"));
}

pub const BUILTINS_TYPES_DENY_LIST: &[&str] = &[
    "Attribute",
    "bool",
    "bytes",
    "builtin_function_or_method",
    "dict",
    "float",
    "function",
    "int",
    "list",
    "range",
    "string",
    "struct",
    "Target",
    "tuple",
    "None",
    "NoneType",
];

pub const BUILTINS_VALUES_DENY_LIST: &[&str] = &[
    "False",
    "True",
    "None",
    "abs",
    "all",
    "any",
    "bool",
    "dict",
    "dir",
    "enumerate",
    "fail",
    "float",
    "getattr",
    "hasattr",
    "hash",
    "int",
    "len",
    "list",
    "max",
    "min",
    "print",
    "range",
    "repr",
    "reversed",
    "sorted",
    "str",
    "tuple",
    "type",
    "zip",
];

pub const KNOWN_PROVIDER_TYPES: &[&str] = &[
    "AnalysisTestResultInfo",
    "AndroidNeverLinkLibrariesProvider",
    "ApkInfo",
    "BaselineProfileProvider",
    "CcInfo",
    "CcToolchainConfigInfo",
    "CcToolchainInfo",
    "ConstraintSettingInfo",
    "ConstraintValueInfo",
    "DebugPackageInfo",
    "DefaultInfo",
    "ExecutionInfo",
    "FeatureFlagInfo",
    "FilesToRunProvider",
    "GeneratedExtensionRegistryProvider",
    "IncompatiblePlatformProvider",
    "InstrumentedFilesInfo",
    "java_compilation_info",
    "java_output_jars",
    "JavaRuntimeInfo",
    "JavaToolchainInfo",
    "MaterializedDepsInfo",
    "ObjcProvider",
    "OutputGroupInfo",
    "PackageSpecificationInfo",
    "PlatformInfo",
    "ProguardSpecProvider",
    "ProtoRegistryProvider",
    "PyInfo",
    "PyRuntimeInfo",
    "RunEnvironmentInfo",
    "TemplateVariableInfo",
    "ToolchainInfo",
    "ToolchainTypeInfo",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum APIContext {
    Bzl,
    Build,
    Module,
    Repo,
    Workspace,
    Prelude,
    Cquery,
    Vendor,
    Scl,
    Bazelrc,
    Bazeliskrc,
}

impl APIContext {
    pub const fn is_starlark(&self) -> bool {
        !matches!(self, Self::Bazelrc | Self::Bazeliskrc)
    }
}

#[expect(clippy::case_sensitive_file_extension_comparisons)]
pub fn is_build_file_name(file_name: &str) -> bool {
    file_name == "BUILD"
        || file_name.starts_with("BUILD.")
        || file_name.ends_with(".BUILD")
        || file_name.ends_with(".BUILD.bazel")
}

pub fn is_bazelrc_file_name(file_name: &str) -> bool {
    file_name == ".bazelrc"
        || (file_name.ends_with(".bazelrc") && file_name.len() > ".bazelrc".len())
        || (file_name.starts_with(".bazelrc.") && file_name.len() > ".bazelrc.".len())
}

pub fn is_bazeliskrc_file_name(file_name: &str) -> bool {
    file_name == ".bazeliskrc"
        || (file_name.ends_with(".bazeliskrc") && file_name.len() > ".bazeliskrc".len())
}

pub fn load_builtins(path: impl AsRef<Path>) -> anyhow::Result<Builtins> {
    let data = fs::read(path)?;
    decode_builtins(&data)
}

pub fn decode_builtins(data: &[u8]) -> anyhow::Result<Builtins> {
    let builtins = Builtins::decode(data)?;
    Ok(builtins)
}

pub fn resolve_workspace(from: impl AsRef<Path>) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let mut package: Option<PathBuf> = None;
    for ancestor in from
        .as_ref()
        .ancestors()
        .filter(|ancestor| ancestor.is_dir())
    {
        for entry in fs::read_dir(ancestor)? {
            match entry
                .ok()
                .map(|entry| entry.file_name())
                .as_ref()
                .and_then(|file_name| file_name.to_str())
            {
                Some("WORKSPACE" | "WORKSPACE.bazel" | "MODULE.bazel" | "REPO.bazel") => {
                    return Ok(Some((
                        ancestor.to_path_buf(),
                        package.unwrap_or_else(|| ancestor.to_path_buf()),
                    )));
                }
                Some(file_name) if is_build_file_name(file_name) => {
                    package.get_or_insert_with(|| ancestor.to_path_buf());
                }
                _ => {}
            }
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;

    use super::APIContext;
    use super::is_bazeliskrc_file_name;
    use super::is_bazelrc_file_name;
    use super::is_build_file_name;
    use super::resolve_workspace;

    #[test]
    fn bazelrc_and_bazeliskrc_file_names() {
        assert!(is_bazelrc_file_name(".bazelrc"));
        assert!(is_bazelrc_file_name("ci.bazelrc"));
        assert!(is_bazelrc_file_name(".bazelrc.user"));
        assert!(!is_bazelrc_file_name("bazelrc"));
        assert!(!is_bazelrc_file_name(".bazelrc."));
        assert!(!is_bazelrc_file_name("foo.bazelrc.bak"));

        assert!(is_bazeliskrc_file_name(".bazeliskrc"));
        assert!(is_bazeliskrc_file_name("ci.bazeliskrc"));
        assert!(!is_bazeliskrc_file_name("bazeliskrc"));
        assert!(!is_bazeliskrc_file_name(".bazeliskrc.bak"));

        assert!(APIContext::Bzl.is_starlark());
        assert!(APIContext::Build.is_starlark());
        assert!(!APIContext::Bazelrc.is_starlark());
        assert!(!APIContext::Bazeliskrc.is_starlark());
    }

    #[test]
    fn build_file_names() {
        assert!(is_build_file_name("BUILD"));
        assert!(is_build_file_name("BUILD.bazel"));
        assert!(is_build_file_name("BUILD.foo"));
        assert!(is_build_file_name("foo.BUILD"));
        assert!(is_build_file_name("foo.BUILD.bazel"));

        assert!(!is_build_file_name("fooBUILD"));
        assert!(!is_build_file_name("BUILDING"));
        assert!(!is_build_file_name("WORKSPACE"));
    }

    #[test]
    fn resolve_workspace_uses_build_file_name_variants() -> io::Result<()> {
        let temp_dir =
            std::env::temp_dir().join(format!("pesto-resolve-workspace-{}", std::process::id()));
        let workspace = temp_dir.join("workspace");
        let package = workspace.join("pkg");
        let source = package.join("source.bzl");

        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&package)?;
        fs::write(workspace.join("MODULE.bazel"), "")?;
        fs::write(package.join("BUILD.foo"), "")?;
        fs::write(&source, "")?;

        assert_eq!(resolve_workspace(&source)?, Some((workspace, package)));

        fs::remove_dir_all(&temp_dir)?;
        Ok(())
    }
}
