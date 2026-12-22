use pesto_common::Db as _;
use pesto_common::FileId;

use crate::Database;

pub(crate) fn show_hir(db: &Database, file_id: FileId) -> Option<String> {
    let file = db.get_file(file_id)?;
    if !file.api_context(db).is_starlark() {
        return None;
    }
    Some("Note: This functionality is now deprecated.".to_string())
}
