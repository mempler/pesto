use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_syntax::TextRange;

use crate::Database;
use crate::build_targets;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeLens {
    pub range: TextRange,
    pub title: String,
    pub command: String,
    pub arguments: Vec<String>,
}

pub(crate) fn code_lens(db: &Database, file_id: FileId) -> Option<Vec<CodeLens>> {
    let file = db.get_file(file_id)?;
    if file.info(db)
        != (FileInfo {
            api_context: APIContext::Build,
            is_external: false,
        })
    {
        return Some(Vec::new());
    }

    let mut lenses = Vec::new();
    let build = build_targets::targets_in_build_file(db, file_id)?;
    for target in &build.targets {
        let rule_name = &target.rule_kind;
        if rule_name == "exports_files" {
            continue;
        }
        let label = format!("//{}:{}", target.package, target.name);
        let range = target.callee_range;
        let ref_count =
            build_targets::find_target_references(db, file_id, &target.package, &target.name)
                .into_iter()
                .filter(|r| r.kind != build_targets::TargetRefKind::DeclarationName)
                .count();
        lenses.push(CodeLens {
            range,
            title: format!("Build {label}"),
            command: "pesto.bazelBuild".to_string(),
            arguments: vec![label.clone()],
        });
        if rule_name.ends_with("_test") || rule_name == "test_suite" {
            lenses.push(CodeLens {
                range,
                title: format!("Test {label}"),
                command: "pesto.bazelTest".to_string(),
                arguments: vec![label],
            });
        }
        if ref_count > 0 {
            lenses.push(CodeLens {
                range,
                title: if ref_count == 1 {
                    "1 reference".to_string()
                } else {
                    format!("{ref_count} references")
                },
                command: String::new(),
                arguments: Vec::new(),
            });
        }
    }

    Some(lenses)
}

#[cfg(test)]
mod tests {
    use pesto_bazel::APIContext;
    use pesto_common::FileInfo;
    use pesto_hir::Fixture;

    use crate::Analysis;

    #[test]
    fn test_code_lens_build_and_test_targets() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let build_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            r#"
rust_library(name = "mylib")
rust_test(name = "mytest")
"#,
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let lenses = analysis.snapshot().code_lens(build_id).unwrap().unwrap();
        let titles: Vec<&str> = lenses.iter().map(|l| l.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Build //pkg:mylib",
                "Build //pkg:mytest",
                "Test //pkg:mytest",
            ]
        );
    }
}
