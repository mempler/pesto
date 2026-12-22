use pesto_common::Db as _;
use pesto_syntax::TextRange;

use crate::Database;
use crate::FilePosition;
use crate::find_references::find_symbol_occurrences;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentHighlightKind {
    Text,
    Read,
    Write,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentHighlight {
    pub range: TextRange,
    pub kind: DocumentHighlightKind,
}

pub(crate) fn document_highlight(
    db: &Database,
    pos: FilePosition,
) -> Option<Vec<DocumentHighlight>> {
    if let Some(file) = db.get_file(pos.file_id) {
        match file.api_context(db) {
            pesto_bazel::APIContext::Bazelrc => {
                return crate::bazelrc::document_highlight(db, pos);
            }
            pesto_bazel::APIContext::Bazeliskrc => {
                return crate::bazeliskrc::document_highlight(db, pos);
            }
            _ => {}
        }
    }
    let res = find_symbol_occurrences(db, pos, false, false)?;
    Some(
        res.occurrences
            .into_iter()
            .filter(|occ| occ.file_id == pos.file_id)
            .map(|occ| DocumentHighlight {
                range: occ.range,
                kind: if occ.is_write {
                    DocumentHighlightKind::Write
                } else {
                    DocumentHighlightKind::Read
                },
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::DocumentHighlightKind;
    use crate::Analysis;
    use crate::FilePosition;

    #[test]
    fn test_document_highlight_read_and_write() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
x = 1
y = x$0 + 2
x = y
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let highlights = analysis
            .snapshot()
            .document_highlight(pos)
            .unwrap()
            .unwrap();
        let kinds = highlights.into_iter().map(|h| h.kind).collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                DocumentHighlightKind::Write,
                DocumentHighlightKind::Read,
                DocumentHighlightKind::Write,
            ]
        );
    }

    #[test]
    fn test_document_highlight_for_loop() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
def f():
    for i$0tem in [1, 2]:
        print(item)
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let highlights = analysis
            .snapshot()
            .document_highlight(pos)
            .unwrap()
            .unwrap();
        let kinds = highlights.into_iter().map(|h| h.kind).collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![DocumentHighlightKind::Write, DocumentHighlightKind::Read]
        );
    }
}
