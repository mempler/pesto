use pesto_common::parse;
use pesto_common::Db as _;
use pesto_common::FileId;

use crate::Database;

pub(crate) fn show_syntax_tree(db: &Database, file_id: FileId) -> Option<String> {
    let file = db.get_file(file_id)?;
    let parse = parse(db, file);
    Some(format!("{:#?}", parse.syntax(db)))
}
