use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_syntax::LineIndex;

use crate::Database;

pub(crate) fn line_index(db: &Database, file_id: FileId) -> Option<&LineIndex> {
    let file = db.get_file(file_id)?;
    Some(pesto_common::line_index(db, file))
}
