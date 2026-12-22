use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::parse;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;

use crate::Database;
use crate::util::pick_best_token;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionRange {
    pub range: TextRange,
    pub parent: Option<Box<Self>>,
}

pub(crate) fn selection_ranges(
    db: &Database,
    file_id: FileId,
    positions: Vec<TextSize>,
) -> Option<Vec<SelectionRange>> {
    let file = db.get_file(file_id)?;
    match file.api_context(db) {
        pesto_bazel::APIContext::Bazelrc => {
            return crate::bazelrc::selection_ranges(db, file_id, positions);
        }
        pesto_bazel::APIContext::Bazeliskrc => {
            return crate::bazeliskrc::selection_ranges(db, file_id, positions);
        }
        _ => {}
    }
    let parse = parse(db, file);
    let root = parse.syntax(db);
    let mut results = Vec::with_capacity(positions.len());

    for pos in positions {
        let token = pick_best_token(root.token_at_offset(pos), |kind| match kind {
            T![ident] => 2,
            T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
            kind if kind.is_trivia_token() => 0,
            _ => 1,
        });

        let mut chain = Vec::new();
        if let Some(tok) = token {
            chain.push(tok.text_range());
            for ancestor in tok.parent_ancestors() {
                let r = ancestor.text_range();
                if chain.last() != Some(&r) {
                    chain.push(r);
                }
            }
        } else {
            chain.push(root.text_range());
        }

        let mut current: Option<SelectionRange> = None;
        for range in chain.into_iter().rev() {
            current = Some(SelectionRange {
                range,
                parent: current.map(Box::new),
            });
        }
        if let Some(sel) = current {
            results.push(sel);
        }
    }

    Some(results)
}

#[cfg(test)]
mod tests {
    use crate::Analysis;

    #[test]
    fn test_selection_ranges_hierarchy() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
def foo():
    return a$0bc + 1
"#,
        );
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let ranges = analysis
            .snapshot()
            .selection_ranges(file_id, vec![pos])
            .unwrap()
            .unwrap();
        assert_eq!(ranges.len(), 1);

        let mut depth = 0;
        let mut prev_len = 0;
        let mut cur = Some(&ranges[0]);
        while let Some(sr) = cur {
            let len: u32 = sr.range.len().into();
            assert!(len >= prev_len);
            prev_len = len;
            depth += 1;
            cur = sr.parent.as_deref();
        }
        assert!(depth >= 4);
    }
}
