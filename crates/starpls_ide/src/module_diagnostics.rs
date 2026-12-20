use std::collections::HashSet;

use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::Diagnostic;
use starpls_common::DiagnosticTag;
use starpls_common::Dialect;
use starpls_common::FileId;
use starpls_common::FileRange;
use starpls_common::Severity;
use starpls_hir::Semantics;

use crate::bzlmod;
use crate::Database;

pub(crate) fn module_diagnostics(db: &Database, file_id: FileId) -> Vec<Diagnostic> {
    if !bzlmod::is_non_external_module_file(db, file_id) {
        return Vec::new();
    }
    let Some(file) = db.get_file(file_id) else {
        return Vec::new();
    };
    let root = parse(db, file).syntax(db);
    let non_registry_overridden = bzlmod::extract_non_registry_overridden_modules(&root);
    let mut diags = Vec::new();
    let mut seen_deps = HashSet::new();

    for dep in bzlmod::extract_bazel_deps(&root) {
        if !seen_deps.insert(dep.name.clone()) {
            diags.push(Diagnostic {
                message: format!("Duplicate bazel_dep \"{}\"", dep.name),
                severity: Severity::Error,
                range: FileRange {
                    file_id,
                    range: dep.name_range,
                },
                tags: None,
            });
        }

        let (Some(version), Some(version_range)) = (dep.version.as_deref(), dep.version_range)
        else {
            continue;
        };
        if version.is_empty() {
            continue;
        }
        let Some(meta) = db.module_registry.module_metadata(&dep.name, false) else {
            continue;
        };
        if let Some(reason) = meta.yank_reason(version) {
            let message = if reason.is_empty() {
                format!("{}@{} is yanked in the registry", dep.name, version)
            } else {
                format!(
                    "{}@{} is yanked in the registry: {}",
                    dep.name, version, reason
                )
            };
            diags.push(Diagnostic {
                message,
                severity: Severity::Warning,
                range: FileRange {
                    file_id,
                    range: version_range,
                },
                tags: Some(vec![DiagnosticTag::Deprecated]),
            });
        } else if !meta.versions.is_empty()
            && !meta.contains_version(version)
            && !non_registry_overridden.contains(&dep.name)
        {
            let latest_hint = meta
                .latest_non_yanked_version()
                .map(|latest| format!(" (latest: {})", latest))
                .unwrap_or_default();
            diags.push(Diagnostic {
                message: format!(
                    "Version \"{}\" of module \"{}\" not found in registry{}",
                    version, dep.name, latest_hint
                ),
                severity: Severity::Error,
                range: FileRange {
                    file_id,
                    range: version_range,
                },
                tags: None,
            });
        }
    }

    for ov in bzlmod::extract_overrides(&root) {
        if ov.directive != "single_version_override" {
            continue;
        }
        let (Some(version), Some(version_range)) = (ov.version.as_deref(), ov.version_range) else {
            continue;
        };
        if version.is_empty() {
            continue;
        }
        let Some(meta) = db.module_registry.module_metadata(&ov.module_name, false) else {
            continue;
        };
        if let Some(reason) = meta.yank_reason(version) {
            let message = if reason.is_empty() {
                format!("{}@{} is yanked in the registry", ov.module_name, version)
            } else {
                format!(
                    "{}@{} is yanked in the registry: {}",
                    ov.module_name, version, reason
                )
            };
            diags.push(Diagnostic {
                message,
                severity: Severity::Warning,
                range: FileRange {
                    file_id,
                    range: version_range,
                },
                tags: Some(vec![DiagnosticTag::Deprecated]),
            });
        }
    }

    let sema = Semantics::new(db);
    for call in bzlmod::extract_use_extension_calls(&root) {
        if call.ext_name.is_empty() {
            continue;
        }
        let Ok(Some(loaded)) = db.load_file(&call.bzl_file, Dialect::Bazel, file_id) else {
            continue;
        };
        let exported = sema
            .scope_for_module(loaded)
            .exports()
            .any(|(n, _)| n.as_str() == call.ext_name);
        if !exported {
            diags.push(Diagnostic {
                message: format!(
                    "Symbol \"{}\" is not exported by \"{}\"",
                    call.ext_name, call.bzl_file
                ),
                severity: Severity::Error,
                range: FileRange {
                    file_id,
                    range: call.ext_name_range,
                },
                tags: None,
            });
        }
    }

    let bindings = bzlmod::extract_use_extension_bindings(&root);
    let mut seen_use_repos = HashSet::new();
    for call in bzlmod::extract_use_repo_calls(&root) {
        if call.directive != "use_repo" {
            continue;
        }
        let ext_specs = bindings
            .get(&call.proxy_name)
            .map(|(bzl_file, ext_name)| {
                db.module_registry
                    .extension_generated_repo_specs(bzl_file, ext_name)
            })
            .unwrap_or_default();
        let tag_repos: HashSet<String> =
            bzlmod::extract_tag_declared_repos(&root, &call.proxy_name)
                .into_iter()
                .map(|(n, _)| n)
                .collect();
        for entry in call.repos {
            if !seen_use_repos.insert(entry.local_name.clone()) {
                diags.push(Diagnostic {
                    message: format!("Duplicate repo \"{}\" in use_repo", entry.local_name),
                    severity: Severity::Warning,
                    range: FileRange {
                        file_id,
                        range: entry.range,
                    },
                    tags: None,
                });
            }
            if !ext_specs.is_empty()
                && !entry.original_name.is_empty()
                && !ext_specs.iter().any(|s| s.name == entry.original_name)
                && !tag_repos.contains(&entry.original_name)
            {
                let ext_label = bindings
                    .get(&call.proxy_name)
                    .map(|(b, e)| format!("{b} % {e}"))
                    .unwrap_or_else(|| call.proxy_name.clone());
                diags.push(Diagnostic {
                    message: format!(
                        "Repository \"{}\" is not generated by extension \"{}\" in MODULE.bazel.lock",
                        entry.original_name, ext_label
                    ),
                    severity: Severity::Warning,
                    range: FileRange {
                        file_id,
                        range: entry.range,
                    },
                    tags: None,
                });
            }
        }
    }

    diags
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use starpls_bazel::bzlmod::ModuleMetadata;
    use starpls_bazel::APIContext;
    use starpls_common::Dialect;
    use starpls_common::FileInfo;
    use starpls_hir::Fixture;

    use super::*;
    use crate::Analysis;
    use crate::FakeModuleRegistry;

    #[test]
    fn test_module_diagnostics_dup_yanked_and_unknown() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut metadata = HashMap::new();
        metadata.insert(
            "rules_rust".to_string(),
            ModuleMetadata {
                name: "rules_rust".to_string(),
                homepage: None,
                repository: Vec::new(),
                versions: vec!["0.76.0".to_string(), "0.75.0".to_string()],
                yanked_versions: HashMap::from([(
                    "0.75.0".to_string(),
                    "broken release".to_string(),
                )]),
            },
        );
        metadata.insert(
            "bazel_skylib".to_string(),
            ModuleMetadata {
                name: "bazel_skylib".to_string(),
                homepage: None,
                repository: Vec::new(),
                versions: vec!["1.9.2".to_string()],
                yanked_versions: HashMap::new(),
            },
        );
        analysis.set_module_registry(Arc::new(FakeModuleRegistry {
            metadata,
            ..Default::default()
        }));

        let mut fixture = Fixture::new(&mut analysis.db);
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            r#"
bazel_dep(name = "rules_rust", version = "0.75.0")
bazel_dep(name = "rules_rust", version = "0.76.0")
bazel_dep(name = "bazel_skylib", version = "9.9.9")
bazel_dep(name = "bazel_skylib", version = "9.9.8")
local_path_override(module_name = "bazel_skylib", path = "../skylib")
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Module,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(file_id).unwrap();
        assert!(diags.iter().any(
            |d| d.message.contains("yanked") && d.tags == Some(vec![DiagnosticTag::Deprecated])
        ));
        assert!(diags
            .iter()
            .any(|d| d.message.contains("Duplicate bazel_dep \"rules_rust\"")));
        // bazel_skylib has local_path_override so unknown version should NOT be flagged.
        assert!(!diags.iter().any(|d| d.message.contains("not found")));
    }

    #[test]
    fn test_module_diagnostics_unknown_version() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut metadata = HashMap::new();
        metadata.insert(
            "bazel_skylib".to_string(),
            ModuleMetadata {
                name: "bazel_skylib".to_string(),
                homepage: None,
                repository: Vec::new(),
                versions: vec!["1.9.2".to_string()],
                yanked_versions: HashMap::new(),
            },
        );
        analysis.set_module_registry(Arc::new(FakeModuleRegistry {
            metadata,
            ..Default::default()
        }));
        let mut fixture = Fixture::new(&mut analysis.db);
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            r#"bazel_dep(name = "bazel_skylib", version = "9.9.9")"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Module,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(file_id).unwrap();
        assert!(diags
            .iter()
            .any(|d| d.message.contains("Version \"9.9.9\"") && d.message.contains("1.9.2")));
    }

    #[test]
    fn test_module_diagnostics_use_extension_and_use_repo() {
        let (mut analysis, loader) = Analysis::new_for_test();
        analysis.set_module_registry(Arc::new(FakeModuleRegistry {
            ext_repos: HashMap::from([(
                (
                    "@rules_rust//rust:extensions.bzl".to_string(),
                    "rust".to_string(),
                ),
                vec!["rust_toolchains".to_string()],
            )]),
            ..Default::default()
        }));
        let mut fixture = Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "@rules_rust//rust:extensions.bzl",
            "def real_ext():\n    pass\n",
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Bzl,
                is_external: true,
            }),
        );
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
bad = use_extension("@rules_rust//rust:extensions.bzl", "missing_ext")
use_repo(rust, "rust_toolchains", "rust_toolchains", "unknown_repo")
"#,
            Dialect::Bazel,
            Some(FileInfo::Bazel {
                api_context: APIContext::Module,
                is_external: false,
            }),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let diags = analysis.snapshot().diagnostics(file_id).unwrap();
        assert!(diags
            .iter()
            .any(|d| d.message.contains("Symbol \"missing_ext\" is not exported")));
        assert!(diags
            .iter()
            .any(|d| d.message.contains("Duplicate repo \"rust_toolchains\"")));
        assert!(diags.iter().any(|d| d
            .message
            .contains("Repository \"unknown_repo\" is not generated")));
    }
}
