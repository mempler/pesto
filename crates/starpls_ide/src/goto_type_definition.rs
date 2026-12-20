use starpls_common::parse;
use starpls_common::Db as _;
use starpls_hir::Semantics;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::{self};
use starpls_syntax::T;

use crate::util::pick_best_token;
use crate::Database;
use crate::FilePosition;
use crate::Location;

pub(crate) fn goto_type_definition(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
) -> Option<Vec<Location>> {
    let file = db.get_file(file_id)?;
    let sema = Semantics::new(db);
    let parsed = sema.parse(file);
    let token = pick_best_token(parsed.syntax(db).token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;
    let parent = token.parent()?;

    let ty = if let Some(expr) = ast::Expression::cast(parent.clone()) {
        sema.type_of_expr(file, &expr)?
    } else {
        let name = ast::Name::cast(parent)?;
        let name_parent = name.syntax().parent()?;
        if let Some(param) = ast::Parameter::cast(name_parent.clone()) {
            sema.resolve_param(file, &param)?.1
        } else {
            let dot = ast::DotExpr::cast(name_parent)?;
            sema.type_of_expr(file, &ast::Expression::Dot(dot))?
        }
    };

    let source = ty.definition_source(db)?;
    let target_file = source.file;
    let target_root = parse(db, target_file).syntax(db);
    let node = source.value.to_node(&target_root);
    Some(vec![Location {
        file_id: target_file.id(db),
        range: node.text_range(),
    }])
}

#[cfg(test)]
mod tests {
    use crate::Analysis;
    use crate::FilePosition;

    #[test]
    fn test_goto_type_definition_provider() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
MyInfo = provider(fields = {"x": "doc"})
info = MyInfo(x = 1)
in$0fo
"#,
        );
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let locs = analysis
            .snapshot()
            .goto_type_definition(pos)
            .unwrap()
            .expect("expected type definition location");
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].file_id, pos.file_id);
    }
}
