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
