use pesto_common::Db as _;
use pesto_syntax::TextRange;

use crate::Database;
use crate::FilePosition;
use crate::find_references::OccurrenceKind;
use crate::find_references::find_symbol_occurrences;

pub(crate) fn linked_editing_ranges(db: &Database, pos: FilePosition) -> Option<Vec<TextRange>> {
    let file = db.get_file(pos.file_id)?;
    if !file.api_context(db).is_starlark() {
        return None;
    }
    let res = find_symbol_occurrences(db, pos, false, false)?;
    if res
        .occurrences
        .iter()
        .any(|occ| occ.kind != OccurrenceKind::Ident)
    {
        return None;
    }
    let mut ranges: Vec<TextRange> = res
        .occurrences
        .into_iter()
        .filter(|occ| occ.file_id == pos.file_id)
        .map(|occ| occ.range)
        .collect();
    if ranges.len() < 2 {
        return None;
    }
    ranges.sort_by_key(|r| (r.start(), r.end()));
    ranges.dedup();
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use crate::Analysis;
    use crate::FilePosition;

    #[test]
    fn test_linked_editing_ranges() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
def f():
    item = 1
    return i$0tem + item
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let ranges = analysis
            .snapshot()
            .linked_editing_ranges(pos)
            .unwrap()
            .unwrap();
        assert_eq!(ranges.len(), 3);
    }
}
