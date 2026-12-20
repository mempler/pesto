use std::collections::BTreeMap;

use starpls_common::parse;
use starpls_common::Db as _;
use starpls_common::File;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_hir::Callable;
use starpls_hir::Name;
use starpls_hir::ScopeDef;
use starpls_hir::Semantics;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;
use starpls_syntax::T;

use crate::document_symbols::SymbolKind;
use crate::util::pick_best_token;
use crate::Database;
use crate::FilePosition;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallHierarchyItem {
    pub name: String,
    pub kind: SymbolKind,
    pub detail: Option<String>,
    pub file_id: FileId,
    pub range: TextRange,
    pub selection_range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallHierarchyIncomingCall {
    pub from: CallHierarchyItem,
    pub from_ranges: Vec<TextRange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallHierarchyOutgoingCall {
    pub to: CallHierarchyItem,
    pub from_ranges: Vec<TextRange>,
}

fn item_from_def_stmt(
    db: &Database,
    file: File,
    def_stmt: &ast::DefStmt,
) -> Option<CallHierarchyItem> {
    let name_node = def_stmt.name()?;
    let name = name_node.name()?.text().to_string();
    let file_id = file.id(db);
    let detail = db.resolve_file_label(file_id);
    Some(CallHierarchyItem {
        name,
        kind: SymbolKind::Function,
        detail,
        file_id,
        range: def_stmt.syntax().text_range(),
        selection_range: name_node.syntax().text_range(),
    })
}

fn module_item(db: &Database, file: File) -> CallHierarchyItem {
    let file_id = file.id(db);
    let label = db
        .resolve_file_label(file_id)
        .unwrap_or_else(|| "<module>".to_string());
    let root_range = parse(db, file).syntax(db).text_range();
    let start = root_range.start();
    CallHierarchyItem {
        name: label,
        kind: SymbolKind::Module,
        detail: None,
        file_id,
        range: TextRange::new(start, start),
        selection_range: TextRange::new(start, start),
    }
}

fn def_stmt_for_callable(
    db: &Database,
    sema: &Semantics,
    callable: &Callable,
) -> Option<(File, ast::DefStmt)> {
    if !callable.is_user_defined() {
        return None;
    }
    let file = callable.file()?;
    let root = sema.parse(file).syntax(db);
    let target_name = callable.name(db);
    // Find matching def statement using ScopeDef::syntax_node_ptr.
    let ptr = ScopeDef::Callable(callable.clone()).syntax_node_ptr(db)?;
    let node = ptr.value.try_to_node(&root)?;
    if let Some(def_stmt) = ast::DefStmt::cast(node.clone()) {
        return Some((file, def_stmt));
    }
    if let Some(def_stmt) = node.parent().and_then(ast::DefStmt::cast) {
        return Some((file, def_stmt));
    }
    // Fallback: match by name at module level.
    let module = ast::Module::cast(root)?;
    for stmt in module.statements() {
        if let ast::Statement::Def(def_stmt) = stmt {
            if def_stmt
                .name()
                .and_then(|n| n.name())
                .is_some_and(|t| t.text() == target_name.as_str())
            {
                return Some((file, def_stmt));
            }
        }
    }
    None
}

fn resolve_target_callable(
    db: &Database,
    sema: &Semantics,
    FilePosition { file_id, pos }: FilePosition,
) -> Option<(Callable, File, ast::DefStmt)> {
    let file = db.get_file(file_id)?;
    let root = sema.parse(file).syntax(db);
    let token = pick_best_token(root.token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;
    let parent = token.parent()?;

    if let Some(name) = ast::Name::cast(parent.clone()) {
        let def_stmt = name.syntax().parent().and_then(ast::DefStmt::cast)?;
        let callable = sema.resolve_def_stmt(file, &def_stmt)?;
        Some((callable, file, def_stmt))
    } else if let Some(name_ref) = ast::NameRef::cast(parent) {
        let name = Name::from_ast_name_ref(name_ref.clone());
        let expr = ast::Expression::Name(name_ref);
        let scope = sema.scope_for_expr(file, &expr)?;
        let mut def = scope.resolve_name(&name).into_iter().next()?;
        if let ScopeDef::LoadItem(load_item) = def {
            def = sema.def_for_load_item(&load_item)?;
        }
        let ScopeDef::Callable(callable) = def else {
            return None;
        };
        let (target_file, def_stmt) = def_stmt_for_callable(db, sema, &callable)?;
        Some((callable, target_file, def_stmt))
    } else {
        None
    }
}

pub(crate) fn prepare_call_hierarchy(
    db: &Database,
    pos: FilePosition,
) -> Option<Vec<CallHierarchyItem>> {
    let sema = Semantics::new(db);
    let (_, file, def_stmt) = resolve_target_callable(db, &sema, pos)?;
    let item = item_from_def_stmt(db, file, &def_stmt)?;
    Some(vec![item])
}

pub(crate) fn incoming_calls(
    db: &Database,
    pos: FilePosition,
) -> Option<Vec<CallHierarchyIncomingCall>> {
    let sema = Semantics::new(db);
    let (target_callable, _, _) = resolve_target_callable(db, &sema, pos)?;
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    let mut grouped: BTreeMap<
        (FileId, starpls_syntax::TextSize, starpls_syntax::TextSize),
        (CallHierarchyItem, Vec<TextRange>),
    > = BTreeMap::new();

    for fid in file_ids {
        let Some(file) = db.get_file(fid) else {
            continue;
        };
        if matches!(
            file.info(db),
            Some(FileInfo::Bazel {
                is_external: true,
                ..
            })
        ) {
            continue;
        }
        let root = parse(db, file).syntax(db);
        for node in root.descendants() {
            let Some(call) = ast::CallExpr::cast(node) else {
                continue;
            };
            let Some(callee_callable) = sema.resolve_call_expr(file, &call) else {
                continue;
            };
            if callee_callable != target_callable {
                continue;
            }
            let call_range = call
                .callee()
                .map(|c| c.syntax().text_range())
                .unwrap_or_else(|| call.syntax().text_range());
            let caller_item = call
                .syntax()
                .ancestors()
                .find_map(ast::DefStmt::cast)
                .and_then(|def_stmt| item_from_def_stmt(db, file, &def_stmt))
                .unwrap_or_else(|| module_item(db, file));
            let key = (
                caller_item.file_id,
                caller_item.selection_range.start(),
                caller_item.selection_range.end(),
            );
            grouped
                .entry(key)
                .or_insert_with(|| (caller_item, Vec::new()))
                .1
                .push(call_range);
        }
    }

    Some(
        grouped
            .into_values()
            .map(|(from, from_ranges)| CallHierarchyIncomingCall { from, from_ranges })
            .collect(),
    )
}

pub(crate) fn outgoing_calls(
    db: &Database,
    pos: FilePosition,
) -> Option<Vec<CallHierarchyOutgoingCall>> {
    let sema = Semantics::new(db);
    let (_, file, def_stmt) = resolve_target_callable(db, &sema, pos)?;
    let suite = def_stmt.suite()?;
    let mut grouped: BTreeMap<
        (FileId, starpls_syntax::TextSize, starpls_syntax::TextSize),
        (CallHierarchyItem, Vec<TextRange>),
    > = BTreeMap::new();

    for node in suite.syntax().descendants() {
        let Some(call) = ast::CallExpr::cast(node) else {
            continue;
        };
        let Some(callee_callable) = sema.resolve_call_expr(file, &call) else {
            continue;
        };
        let Some((target_file, target_def)) = def_stmt_for_callable(db, &sema, &callee_callable)
        else {
            continue;
        };
        let Some(to_item) = item_from_def_stmt(db, target_file, &target_def) else {
            continue;
        };
        let call_range = call
            .callee()
            .map(|c| c.syntax().text_range())
            .unwrap_or_else(|| call.syntax().text_range());
        let key = (
            to_item.file_id,
            to_item.selection_range.start(),
            to_item.selection_range.end(),
        );
        grouped
            .entry(key)
            .or_insert_with(|| (to_item, Vec::new()))
            .1
            .push(call_range);
    }

    Some(
        grouped
            .into_values()
            .map(|(to, from_ranges)| CallHierarchyOutgoingCall { to, from_ranges })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use starpls_hir::Fixture;

    use crate::Analysis;
    use crate::FilePosition;

    #[test]
    fn test_call_hierarchy_incoming_and_outgoing() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let defs_id = fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            r#"
def leaf():
    pass

def mid$0dle():
    leaf()
    leaf()
"#,
        );
        let caller_id = fixture.add_file(
            &mut analysis.db,
            "//:caller.bzl",
            r#"
load("//:defs.bzl", "middle")

def entry():
    middle()
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();

        let prepared = analysis
            .snapshot()
            .prepare_call_hierarchy(pos)
            .unwrap()
            .unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].name, "middle");
        assert_eq!(prepared[0].file_id, defs_id);

        let incoming = analysis.snapshot().incoming_calls(pos).unwrap().unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].from.name, "entry");
        assert_eq!(incoming[0].from.file_id, caller_id);

        let outgoing = analysis.snapshot().outgoing_calls(pos).unwrap().unwrap();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].to.name, "leaf");
        assert_eq!(outgoing[0].from_ranges.len(), 2);
    }
}
