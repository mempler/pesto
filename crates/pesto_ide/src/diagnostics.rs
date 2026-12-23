use pesto_bazel::APIContext;
use pesto_common::Db;
use pesto_common::Diagnostic;
use pesto_common::FileId;
use pesto_hir::diagnostics_for_file;

use crate::Database;
use crate::build_diagnostics::build_diagnostics;
use crate::module_diagnostics::module_diagnostics;

pub(crate) fn diagnostics(db: &Database, file_id: FileId) -> Vec<Diagnostic> {
    let Some(file) = db.get_file(file_id) else {
        return Vec::new();
    };
    match file.api_context(db) {
        APIContext::Bazelrc => return crate::bazelrc::diagnostics(db, file_id),
        APIContext::Bazeliskrc => return crate::bazeliskrc::diagnostics(db, file_id),
        _ => {}
    }

    let diagnostics = db.gcx.with_tcx(db, |tcx| tcx.diagnostics_for_file(file));

    // Limit the amount of syntax errors we send, as this many syntax errors probably means something
    // is really wrong with the file being analyzed.
    diagnostics_for_file(db, file)
        .take(128)
        .chain(diagnostics)
        .chain(build_diagnostics(db, file_id))
        .chain(module_diagnostics(db, file_id))
        .collect()
}

#[cfg(test)]
mod tests {
    use pesto_bazel::APIContext;
    use pesto_common::FileId;
    use pesto_common::FileInfo;

    use crate::Analysis;
    use crate::Fixture;
    use crate::LoadFileResult;

    #[test]
    fn checking_an_external_macro_call_does_not_expand_its_unresolved_dependencies() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:BUILD.bazel",
            "load(\"@npm//:defs.bzl\", \"link\")\nvalue = 1\nlink()\nresult = value\n",
            FileInfo {
                api_context: APIContext::Build,
                is_external: false,
            },
        );
        let external = FileInfo {
            api_context: APIContext::Bzl,
            is_external: true,
        };
        let package = fixture.add_file_with_options(
            &mut analysis.db,
            "@npm//:defs.bzl",
            "load(\"@generated//:defs.bzl\", \"impl\")\ndef link():\n    impl()\n",
            external.clone(),
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let transitive = FileId(999);
        loader.0.insert(
            "@generated//:defs.bzl".into(),
            LoadFileResult {
                file_id: transitive,
                info: external,
                contents: Some("def impl(): pass\n".into()),
            },
        );
        let snapshot = analysis.snapshot();
        assert!(snapshot.diagnostics(id).unwrap().is_empty());
        assert!(
            snapshot.file_contents(transitive).unwrap().is_none(),
            "termination analysis expanded an external macro's dependencies"
        );
        // An explicit request for the macro definition still analyzes its load.
        assert!(snapshot.diagnostics(package).unwrap().is_empty());
        assert!(snapshot.file_contents(transitive).unwrap().is_some());
    }
}
