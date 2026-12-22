use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::parse;

use crate::Database;

pub(crate) fn show_syntax_tree(db: &Database, file_id: FileId) -> Option<String> {
    let file = db.get_file(file_id)?;
    match file.api_context(db) {
        pesto_bazel::APIContext::Bazelrc => return crate::bazelrc::show_syntax_tree(db, file_id),
        pesto_bazel::APIContext::Bazeliskrc => {
            return crate::bazeliskrc::show_syntax_tree(db, file_id);
        }
        _ => {}
    }
    let parse = parse(db, file);
    Some(format!("{:#?}", parse.syntax(db)))
}
