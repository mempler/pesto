use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::line_index;
use pesto_common::parse;
use pesto_syntax::SyntaxNode;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Database;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldingRangeKind {
    Comment,
    Imports,
    Region,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldingRange {
    pub start_line: u32,
    pub end_line: u32,
    pub kind: Option<FoldingRangeKind>,
}

fn node_end_line(node: &SyntaxNode, line_index: &pesto_syntax::LineIndex) -> Option<u32> {
    let last_token = node
        .descendants_with_tokens()
        .filter_map(pesto_syntax::SyntaxElement::into_token)
        .filter(|tok| !tok.kind().is_trivia_token())
        .last()?;
    let end = last_token
        .text_range()
        .end()
        .checked_sub(1.into())
        .unwrap_or_else(|| last_token.text_range().start());
    Some(line_index.line_col(end).line)
}

fn is_foldable_node(node: &SyntaxNode) -> bool {
    ast::DefStmt::can_cast(node.kind())
        || ast::IfStmt::can_cast(node.kind())
        || ast::ForStmt::can_cast(node.kind())
        || ast::CallExpr::can_cast(node.kind())
        || ast::LoadStmt::can_cast(node.kind())
        || ast::ListExpr::can_cast(node.kind())
        || ast::DictExpr::can_cast(node.kind())
        || ast::TupleExpr::can_cast(node.kind())
        || ast::ListComp::can_cast(node.kind())
        || ast::DictComp::can_cast(node.kind())
}

pub(crate) fn folding_ranges(db: &Database, file_id: FileId) -> Option<Vec<FoldingRange>> {
    let file = db.get_file(file_id)?;
    match file.api_context(db) {
        pesto_bazel::APIContext::Bazelrc => return crate::bazelrc::folding_ranges(db, file_id),
        pesto_bazel::APIContext::Bazeliskrc => {
            return crate::bazeliskrc::folding_ranges(db, file_id);
        }
        _ => {}
    }
    let parse = parse(db, file);
    let root = parse.syntax(db);
    let line_index = line_index(db, file);
    let mut ranges = Vec::new();

    // 1. Multi-line structural nodes.
    for node in root.descendants() {
        if !is_foldable_node(&node) {
            continue;
        }
        let start_line = line_index.line_col(node.text_range().start()).line;
        let Some(end_line) = node_end_line(&node, line_index) else {
            continue;
        };
        if end_line > start_line {
            let kind = if ast::LoadStmt::can_cast(node.kind()) {
                Some(FoldingRangeKind::Imports)
            } else {
                Some(FoldingRangeKind::Region)
            };
            ranges.push(FoldingRange {
                start_line,
                end_line,
                kind,
            });
        }
    }

    // 2. Contiguous top-level load statement blocks (2+ consecutive loads).
    if let Some(module) = ast::Module::cast(root) {
        let mut block_start: Option<u32> = None;
        let mut block_end: Option<u32> = None;
        let mut block_count: usize = 0;

        let flush = |ranges: &mut Vec<FoldingRange>,
                     start: &mut Option<u32>,
                     end: &mut Option<u32>,
                     count: &mut usize| {
            if let (Some(s), Some(e)) = (*start, *end)
                && *count >= 2
                && e > s
            {
                ranges.push(FoldingRange {
                    start_line: s,
                    end_line: e,
                    kind: Some(FoldingRangeKind::Imports),
                });
            }
            *start = None;
            *end = None;
            *count = 0;
        };

        for stmt in module.statements() {
            if let ast::Statement::Load(load_stmt) = stmt {
                let s = line_index
                    .line_col(load_stmt.syntax().text_range().start())
                    .line;
                let e = node_end_line(load_stmt.syntax(), line_index).unwrap_or(s);
                if block_start.is_none() {
                    block_start = Some(s);
                }
                block_end = Some(e);
                block_count += 1;
            } else {
                flush(
                    &mut ranges,
                    &mut block_start,
                    &mut block_end,
                    &mut block_count,
                );
            }
        }
        flush(
            &mut ranges,
            &mut block_start,
            &mut block_end,
            &mut block_count,
        );
    }

    // 3. Contiguous comment line blocks (2+ consecutive comment-only lines).
    let contents = file.contents(db);
    let mut comment_start: Option<u32> = None;
    let mut comment_end: Option<u32> = None;
    for (line_idx, line) in contents.lines().enumerate() {
        let line_no = line_idx as u32;
        if line.trim_start().starts_with('#') {
            if comment_start.is_none() {
                comment_start = Some(line_no);
            }
            comment_end = Some(line_no);
        } else {
            if let (Some(s), Some(e)) = (comment_start, comment_end)
                && e > s
            {
                ranges.push(FoldingRange {
                    start_line: s,
                    end_line: e,
                    kind: Some(FoldingRangeKind::Comment),
                });
            }
            comment_start = None;
            comment_end = None;
        }
    }
    if let (Some(s), Some(e)) = (comment_start, comment_end)
        && e > s
    {
        ranges.push(FoldingRange {
            start_line: s,
            end_line: e,
            kind: Some(FoldingRangeKind::Comment),
        });
    }

    ranges.sort_by_key(|r| (r.start_line, r.end_line));
    ranges.dedup();
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use super::FoldingRangeKind;
    use crate::Analysis;

    #[test]
    fn test_folding_ranges() {
        let code = r#"# comment line 1
# comment line 2
load("//:a.bzl", "a")
load("//:b.bzl", "b")

def foo():
    x = [
        1,
        2,
    ]
    return x
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let file_id = *fixture.path_to_file_id.values().next().unwrap();
        let ranges = analysis
            .snapshot()
            .folding_ranges(file_id)
            .unwrap()
            .unwrap();

        assert!(ranges.iter().any(|r| {
            r.kind == Some(FoldingRangeKind::Comment) && r.start_line == 0 && r.end_line == 1
        }));
        assert!(ranges.iter().any(|r| {
            r.kind == Some(FoldingRangeKind::Imports) && r.start_line == 2 && r.end_line == 3
        }));
        assert!(ranges.iter().any(|r| {
            r.kind == Some(FoldingRangeKind::Region) && r.start_line == 5 && r.end_line == 10
        }));
        assert!(ranges.iter().any(|r| {
            r.kind == Some(FoldingRangeKind::Region) && r.start_line == 6 && r.end_line == 9
        }));
    }
}
