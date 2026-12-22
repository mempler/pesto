use pesto_common::Db as _;
use pesto_common::parse;
use pesto_hir::Semantics;
use pesto_syntax::T;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Database;
use crate::FilePosition;
use crate::LocationLink;
use crate::util::pick_best_token;

pub(crate) fn goto_type_definition(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
) -> Option<Vec<LocationLink>> {
    let file = db.get_file(file_id)?;
    if !file.api_context(db).is_starlark() {
        return None;
    }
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

    if let Some(source) = ty.definition_source(db) {
        let target_file = source.file;
        let target_root = parse(db, target_file).syntax(db);
        let node = source.value.to_node(&target_root);
        let range = node.text_range();
        return Some(vec![LocationLink::Local {
            origin_selection_range: Some(token.text_range()),
            target_range: range,
            target_selection_range: range,
            target_file_id: target_file.id(db),
        }]);
    }

    let target = ty.builtin_type_target(db)?;
    crate::builtin_stubs::resolve_builtin_target(db, target, Some(token.text_range()))
}

#[cfg(test)]
mod tests {
    use crate::Analysis;
    use crate::FilePosition;
    use crate::LocationLink;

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
        match &locs[0] {
            LocationLink::Local { target_file_id, .. } => assert_eq!(*target_file_id, pos.file_id),
            other => panic!("expected Local location, got {other:?}"),
        }
    }

    #[test]
    fn test_goto_type_definition_builtin() {
        let (analysis, fixture) = Analysis::from_single_file_fixture(
            r#"
x = "hello"
$0x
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
            .expect("expected builtin type definition");
        assert_eq!(locs.len(), 1);
        assert!(matches!(
            &locs[0],
            LocationLink::Virtual { virtual_path, .. } if virtual_path == "types/string.bzl"
        ));
    }
}
