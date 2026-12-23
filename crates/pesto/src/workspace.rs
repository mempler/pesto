//! Bazel roots, file classification and discovery shared by the CLI and LSP.
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use pesto_bazel::APIContext;
use pesto_common::FileInfo;
use pesto_ide::Analysis;
use pesto_ide::Change;

use crate::document::PathInterner;

pub(crate) fn root_for(path: &Path, fallback: &Path) -> PathBuf {
    pesto_bazel::resolve_workspace(path)
        .ok()
        .flatten()
        .map_or_else(|| fallback.to_owned(), |(root, _)| root)
}

pub(crate) fn classify(path: &Path, workspace: &Path, external: &Path) -> (PathBuf, bool) {
    (
        root_for(path, workspace),
        is_inside_dir(path, external)
            || (!workspace.as_os_str().is_empty() && !is_inside_dir(path, workspace)),
    )
}

pub(crate) fn install_prelude(analysis: &mut Analysis, paths: &PathInterner, root: &Path) {
    let path = root.join("tools/build_rules/prelude_bazel");
    if let Some(id) = paths.lookup_by_path_buf(&path) {
        analysis.set_bazel_prelude_file(id);
        return;
    }
    let Ok(contents) = fs::read_to_string(&path) else {
        return;
    };
    let id = paths.intern_path(path);
    let mut change = Change::default();
    change.create_file(
        id,
        FileInfo {
            api_context: APIContext::Prelude,
            is_external: false,
        },
        contents,
    );
    analysis.apply_change(change);
    analysis.set_bazel_prelude_file(id);
}

pub(crate) fn is_inside_dir(path: &Path, dir: &Path) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    if path.starts_with(dir) {
        return true;
    }
    if let Ok(canon_path) = path.canonicalize()
        && let Ok(canon_dir) = dir.canonicalize()
    {
        return canon_path.starts_with(&canon_dir);
    }
    false
}

pub(crate) fn is_strictly_inside_workspace(root: &Path, workspace: &Path) -> bool {
    if workspace.as_os_str().is_empty() {
        return false;
    }
    if let Ok(canon_root) = root.canonicalize()
        && let Ok(canon_ws) = workspace.canonicalize()
    {
        return canon_root != canon_ws && canon_root.starts_with(&canon_ws);
    }
    root != workspace && root.starts_with(workspace)
}

pub(crate) fn api_context_for_workspace_path(
    workspace: impl AsRef<Path>,
    path: impl AsRef<Path>,
) -> Option<APIContext> {
    let path = path.as_ref();
    let basename = path.file_name().and_then(|name| name.to_str())?;
    match basename {
        "REPO.bazel" => Some(APIContext::Repo),
        "VENDOR.bazel" => Some(APIContext::Vendor),
        "MODULE.bazel" => Some(APIContext::Module),
        path if path.ends_with(".MODULE.bazel") => Some(APIContext::Module),
        "WORKSPACE" | "WORKSPACE.bazel" | "WORKSPACE.bzlmod" => Some(APIContext::Workspace),
        path if pesto_bazel::is_build_file_name(path) => Some(APIContext::Build),
        path if pesto_bazel::is_bazelrc_file_name(path) => Some(APIContext::Bazelrc),
        path if pesto_bazel::is_bazeliskrc_file_name(path) => Some(APIContext::Bazeliskrc),
        path if path.ends_with(".cquery") || path.ends_with(".query.bzl") => {
            Some(APIContext::Cquery)
        }
        _ => match path.extension().and_then(|ext| ext.to_str()) {
            Some("bzl") => Some(APIContext::Bzl),
            Some("scl") => Some(APIContext::Scl),
            _ if path == workspace.as_ref().join("tools/build_rules/prelude_bazel") => {
                Some(APIContext::Prelude)
            }
            _ => None,
        },
    }
}

fn load_bazelignore(workspace: &Path) -> Vec<PathBuf> {
    let Ok(contents) = fs::read_to_string(workspace.join(".bazelignore")) else {
        return Vec::new();
    };
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| PathBuf::from(line.trim_end_matches('/')))
        .collect()
}

fn generated_dir(name: &str) -> bool {
    name.starts_with('.') || name.starts_with("bazel-") || matches!(name, "target" | "node_modules")
}

#[derive(Default, Debug)]
pub(crate) struct IgnoreRules {
    directories: Vec<PathBuf>,
}

impl IgnoreRules {
    pub(crate) fn contains(&self, path: &Path) -> bool {
        self.directories
            .iter()
            .any(|prefix| path.starts_with(prefix))
    }

    fn extend(&mut self, root: &Path) {
        self.directories.extend(
            load_bazelignore(root)
                .iter()
                .filter(|p| {
                    p.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                })
                .map(|p| root.join(p)),
        );
    }

    pub(crate) fn discover<'a>(
        &'a mut self,
        root: &Path,
        start: &Path,
        patterns: &'a [String],
    ) -> impl Iterator<Item = Result<walkdir::DirEntry, walkdir::Error>> + 'a {
        self.extend(root);
        walkdir::WalkDir::new(start)
            .follow_links(false)
            .into_iter()
            .filter_entry(move |entry| {
                let name = entry.file_name().to_string_lossy();
                if patterns.iter().any(|pattern| *pattern == name) {
                    return false;
                }
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_type().is_dir() {
                    let path = entry.path();
                    if generated_dir(&name) || self.contains(path) {
                        return false;
                    }
                    if path.join(".bazelignore").is_file()
                        && ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel", "REPO.bazel"]
                            .iter()
                            .any(|file| path.join(file).is_file())
                    {
                        self.extend(path);
                    }
                }
                true
            })
    }

    pub(crate) fn ignored_event(&self, root: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        if relative.parent().is_some_and(|parent| {
            parent
                .iter()
                .any(|name| generated_dir(&name.to_string_lossy()))
        }) {
            return true;
        }
        self.contains(path)
    }
}
