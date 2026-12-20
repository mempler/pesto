use memchr::memmem::Finder;
use starpls_common::parse;
use starpls_common::Db;
use starpls_common::File;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_hir::Name;
use starpls_hir::ScopeDef;
use starpls_hir::Semantics;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::match_ast;
use starpls_syntax::SyntaxNode;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;
use starpls_syntax::T;

use crate::build_targets;
use crate::util::pick_best_token;
use crate::Database;
use crate::FilePosition;
use crate::Location;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OccurrenceKind {
    Ident,
    DirectLoadItem { original_name: Name },
    AliasedLoadItemString { original_name: Name },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolOccurrence {
    pub(crate) file_id: FileId,
    pub(crate) range: TextRange,
    pub(crate) is_write: bool,
    pub(crate) is_declaration: bool,
    pub(crate) kind: OccurrenceKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolOccurrences {
    pub(crate) name: Name,
    pub(crate) target_range: TextRange,
    pub(crate) is_local_load_rename: bool,
    pub(crate) occurrences: Vec<SymbolOccurrence>,
}

struct FindReferencesHandler<'a> {
    sema: &'a Semantics<'a>,
    file: File,
    name: Name,
    defs: Vec<ScopeDef>,
    occurrences: Vec<SymbolOccurrence>,
}

impl<'a> FindReferencesHandler<'a> {
    fn handle(mut self) -> Vec<SymbolOccurrence> {
        let name = self.name.clone();
        let finder = Finder::new(name.as_str());
        let syntax = self.sema.parse(self.file).syntax(self.sema.db);
        let offsets = finder
            .find_iter(self.file.contents(self.sema.db).as_bytes())
            .map(|index| {
                let offset: TextSize = index.try_into().unwrap();
                offset
            });

        for offset in offsets {
            let Some(token) = syntax.token_at_offset(offset).find(|token| {
                if token.text() == self.name.as_str() {
                    return true;
                }
                if token.kind() == starpls_syntax::SyntaxKind::STRING {
                    return ast::String::cast(token.clone())
                        .and_then(|s| s.value())
                        .is_some_and(|v| v.as_ref() == self.name.as_str());
                }
                false
            }) else {
                continue;
            };
            let Some(parent) = token.parent() else {
                continue;
            };

            match_ast! {
                match parent {
                    ast::Name(name) => self.check_matches_name(name),
                    ast::NameRef(name_ref) => self.check_matches_name_ref(name_ref),
                    ast::DirectLoadItem(direct) => self.check_matches_direct_load_item(direct),
                    _ => ()
                }
            };
        }

        self.occurrences
            .sort_by_key(|occ| (occ.file_id, occ.range.start(), occ.range.end()));
        self.occurrences
            .dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range);

        self.occurrences
    }

    fn check_matches_name(&mut self, node: ast::Name) {
        let Some(parent) = node.syntax().parent() else {
            return;
        };

        if let Some(def_stmt) = ast::DefStmt::cast(parent.clone()) {
            let Some(callable) = self.sema.resolve_def_stmt(self.file, &def_stmt) else {
                return;
            };
            if self.defs.contains(&ScopeDef::Callable(callable)) {
                self.occurrences.push(SymbolOccurrence {
                    file_id: self.file.id(self.sema.db),
                    range: node.syntax().text_range(),
                    is_write: true,
                    is_declaration: true,
                    kind: OccurrenceKind::Ident,
                });
            }
        } else if let Some(param) = ast::Parameter::cast(parent.clone()) {
            let Some((resolved_param, _)) = self.sema.resolve_param(self.file, &param) else {
                return;
            };
            if self.defs.contains(&ScopeDef::Parameter(resolved_param)) {
                self.occurrences.push(SymbolOccurrence {
                    file_id: self.file.id(self.sema.db),
                    range: node.syntax().text_range(),
                    is_write: true,
                    is_declaration: true,
                    kind: OccurrenceKind::Ident,
                });
            }
        } else if let Some(aliased) = ast::AliasedLoadItem::cast(parent) {
            if aliased
                .alias()
                .is_some_and(|alias| alias.syntax() == node.syntax())
            {
                let load_item = ast::LoadItem::Aliased(aliased);
                if let Some(resolved) = self.sema.resolve_load_item(self.file, &load_item) {
                    if self.defs.contains(&ScopeDef::LoadItem(resolved)) {
                        self.occurrences.push(SymbolOccurrence {
                            file_id: self.file.id(self.sema.db),
                            range: node.syntax().text_range(),
                            is_write: true,
                            is_declaration: true,
                            kind: OccurrenceKind::Ident,
                        });
                    }
                }
            }
        }
    }

    fn check_matches_direct_load_item(&mut self, direct: ast::DirectLoadItem) {
        let load_item = ast::LoadItem::Direct(direct.clone());
        let Some(resolved) = self.sema.resolve_load_item(self.file, &load_item) else {
            return;
        };
        if self.defs.contains(&ScopeDef::LoadItem(resolved)) {
            self.occurrences.push(SymbolOccurrence {
                file_id: self.file.id(self.sema.db),
                range: direct.syntax().text_range(),
                is_write: true,
                is_declaration: true,
                kind: OccurrenceKind::DirectLoadItem {
                    original_name: self.name.clone(),
                },
            });
        }
    }

    fn check_matches_name_ref(&mut self, node: ast::NameRef) {
        let Some(scope) = ast::Expression::cast(node.syntax().clone())
            .and_then(|expr| self.sema.scope_for_expr(self.file, &expr))
        else {
            return;
        };
        let is_write = is_write_target(node.syntax());
        let is_declaration = is_write
            && node
                .syntax()
                .parent()
                .and_then(ast::AssignStmt::cast)
                .is_some();
        for def in scope.resolve_name(&self.name).into_iter() {
            if self.defs.contains(&def) {
                self.occurrences.push(SymbolOccurrence {
                    file_id: self.file.id(self.sema.db),
                    range: node.syntax().text_range(),
                    is_write,
                    is_declaration,
                    kind: OccurrenceKind::Ident,
                });

                break;
            }
        }
    }
}

fn is_write_target(node: &SyntaxNode) -> bool {
    let mut cur = node.clone();
    loop {
        let Some(parent) = cur.parent() else {
            return false;
        };
        if let Some(assign) = ast::AssignStmt::cast(parent.clone()) {
            return assign.lhs().is_some_and(|lhs| lhs.syntax() == &cur);
        } else if let Some(for_stmt) = ast::ForStmt::cast(parent.clone()) {
            return for_stmt.targets().is_some_and(|t| t.syntax() == &cur);
        } else if let Some(comp_for) = ast::CompClauseFor::cast(parent.clone()) {
            return comp_for.targets().is_some_and(|t| t.syntax() == &cur);
        } else if ast::TupleExpr::can_cast(parent.kind())
            || ast::ListExpr::can_cast(parent.kind())
            || ast::ParenExpr::can_cast(parent.kind())
            || ast::LoopVariables::can_cast(parent.kind())
        {
            cur = parent;
        } else {
            return false;
        }
    }
}

fn is_renamable_def(def: &ScopeDef) -> bool {
    match def {
        ScopeDef::Variable(var) => var.is_user_defined(),
        ScopeDef::Parameter(_) | ScopeDef::LoadItem(_) => true,
        ScopeDef::Callable(callable) => callable.is_user_defined(),
    }
}

fn is_exported_in_file(sema: &Semantics, file: File, name: &Name, defs: &[ScopeDef]) -> bool {
    if name.as_str().starts_with('_') {
        return false;
    }
    sema.scope_for_module(file)
        .exports()
        .any(|(exp_name, exp_def)| &exp_name == name && defs.contains(&exp_def))
}

fn collect_cross_file_occurrences(
    db: &Database,
    sema: &Semantics,
    def_file: File,
    symbol_name: &Name,
    include_aliased_local_refs: bool,
    out: &mut Vec<SymbolOccurrence>,
) {
    let def_file_id = def_file.id(db);
    let file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();

    for other_id in file_ids {
        if other_id == def_file_id {
            continue;
        }
        let Some(other_file) = db.get_file(other_id) else {
            continue;
        };
        if matches!(
            other_file.info(db),
            Some(FileInfo::Bazel {
                is_external: true,
                ..
            })
        ) {
            continue;
        }
        let root = parse(db, other_file).syntax(db);
        for node in root.descendants() {
            let Some(load_stmt) = ast::LoadStmt::cast(node) else {
                continue;
            };
            if sema.resolve_load_stmt(other_file, &load_stmt) != Some(def_file) {
                continue;
            }
            for item in load_stmt.items() {
                let Some(resolved) = sema.resolve_load_item(other_file, &item) else {
                    continue;
                };
                if resolved.name(db) != *symbol_name {
                    continue;
                }
                match item {
                    ast::LoadItem::Direct(direct) => {
                        let local_occs = FindReferencesHandler {
                            sema,
                            file: other_file,
                            name: symbol_name.clone(),
                            defs: vec![ScopeDef::LoadItem(resolved)],
                            occurrences: vec![],
                        }
                        .handle();
                        if local_occs.is_empty() {
                            out.push(SymbolOccurrence {
                                file_id: other_id,
                                range: direct.syntax().text_range(),
                                is_write: true,
                                is_declaration: true,
                                kind: OccurrenceKind::DirectLoadItem {
                                    original_name: symbol_name.clone(),
                                },
                            });
                        } else {
                            out.extend(local_occs);
                        }
                    }
                    ast::LoadItem::Aliased(aliased) => {
                        if let Some(str_tok) = aliased.name() {
                            out.push(SymbolOccurrence {
                                file_id: other_id,
                                range: str_tok.text_range(),
                                is_write: false,
                                is_declaration: true,
                                kind: OccurrenceKind::AliasedLoadItemString {
                                    original_name: symbol_name.clone(),
                                },
                            });
                        }
                        if include_aliased_local_refs {
                            if let Some(alias_node) = aliased.alias() {
                                let alias_name = Name::from_ast_name(alias_node);
                                let local_occs = FindReferencesHandler {
                                    sema,
                                    file: other_file,
                                    name: alias_name,
                                    defs: vec![ScopeDef::LoadItem(resolved)],
                                    occurrences: vec![],
                                }
                                .handle();
                                out.extend(local_occs);
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn find_symbol_occurrences(
    db: &Database,
    FilePosition { file_id, pos }: FilePosition,
    cross_file: bool,
    include_aliased_local_refs: bool,
) -> Option<SymbolOccurrences> {
    let sema = Semantics::new(db);
    let file = db.get_file(file_id)?;
    let parse = sema.parse(file);
    let token = pick_best_token(parse.syntax(db).token_at_offset(pos), |kind| match kind {
        T![ident] => 2,
        T!['('] | T![')'] | T!['['] | T![']'] | T!['{'] | T!['}'] => 0,
        kind if kind.is_trivia_token() => 0,
        _ => 1,
    })?;
    let node = token.parent()?;

    let (name, target_range, defs, is_load_item_origin) = if let Some(node) =
        ast::NameRef::cast(node.clone())
    {
        let name = Name::from_ast_name_ref(node.clone());
        let scope = sema.scope_for_expr(file, &ast::Expression::cast(node.syntax().clone())?)?;
        let defs = scope
            .resolve_name(&name)
            .into_iter()
            .filter(is_renamable_def)
            .collect::<Vec<_>>();

        if defs.is_empty() {
            return None;
        }
        let is_load = defs.iter().any(|d| matches!(d, ScopeDef::LoadItem(_)));
        (name, node.syntax().text_range(), defs, is_load)
    } else if let Some(direct) = ast::DirectLoadItem::cast(node.clone()) {
        let name_tok = ast::String::cast(direct.name()?)?;
        let (value, offset) = name_tok.value_and_offset()?;
        let start = name_tok.syntax().text_range().start() + TextSize::from(offset);
        let end = start + TextSize::from(value.len() as u32);
        let load_item = ast::LoadItem::Direct(direct);
        let resolved = sema.resolve_load_item(file, &load_item)?;
        let name = resolved.name(db);
        (
            name,
            TextRange::new(start, end),
            vec![ScopeDef::LoadItem(resolved)],
            true,
        )
    } else {
        let name_node = ast::Name::cast(node)?;
        let parent = name_node.syntax().parent()?;
        let name = Name::from_ast_name(name_node.clone());
        let target_range = name_node.syntax().text_range();
        let (def, is_load) = if let Some(def_stmt) = ast::DefStmt::cast(parent.clone()) {
            (
                ScopeDef::Callable(sema.resolve_def_stmt(file, &def_stmt)?),
                false,
            )
        } else if let Some(param) = ast::Parameter::cast(parent.clone()) {
            (
                ScopeDef::Parameter(sema.resolve_param(file, &param)?.0),
                false,
            )
        } else {
            let aliased = ast::AliasedLoadItem::cast(parent)?;
            if aliased
                .alias()
                .is_none_or(|alias| alias.syntax() != name_node.syntax())
            {
                return None;
            }
            (
                ScopeDef::LoadItem(sema.resolve_load_item(file, &ast::LoadItem::Aliased(aliased))?),
                true,
            )
        };
        (name, target_range, vec![def], is_load)
    };

    // If cross-file is requested and cursor is on a load item (or ref to one), follow it
    // back to its defining file when possible.
    if cross_file && is_load_item_origin {
        if let Some(ScopeDef::LoadItem(load_item)) =
            defs.iter().find(|d| matches!(d, ScopeDef::LoadItem(_)))
        {
            if let Some(origin_def) = sema.def_for_load_item(load_item) {
                if let Some(ptr) = origin_def.syntax_node_ptr(db) {
                    let origin_file = ptr.file;
                    let origin_name = load_item.name(db);
                    let mut occurrences = FindReferencesHandler {
                        sema: &sema,
                        file: origin_file,
                        name: origin_name.clone(),
                        defs: vec![origin_def],
                        occurrences: vec![],
                    }
                    .handle();
                    collect_cross_file_occurrences(
                        db,
                        &sema,
                        origin_file,
                        &origin_name,
                        include_aliased_local_refs,
                        &mut occurrences,
                    );
                    return Some(SymbolOccurrences {
                        name: origin_name,
                        target_range,
                        is_local_load_rename: false,
                        occurrences,
                    });
                }
            }
        }
    }

    let mut occurrences = FindReferencesHandler {
        sema: &sema,
        file,
        name: name.clone(),
        defs: defs.clone(),
        occurrences: vec![],
    }
    .handle();

    if cross_file && !is_load_item_origin && is_exported_in_file(&sema, file, &name, &defs) {
        collect_cross_file_occurrences(
            db,
            &sema,
            file,
            &name,
            include_aliased_local_refs,
            &mut occurrences,
        );
    }

    occurrences.sort_by_key(|occ| (occ.file_id, occ.range.start(), occ.range.end()));
    occurrences.dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range);

    Some(SymbolOccurrences {
        name,
        target_range,
        is_local_load_rename: is_load_item_origin,
        occurrences,
    })
}

pub(crate) fn find_references(
    db: &Database,
    pos: FilePosition,
    include_declaration: bool,
) -> Option<Vec<Location>> {
    if let Some(res) = find_symbol_occurrences(db, pos, true, true) {
        return Some(
            res.occurrences
                .into_iter()
                .filter(|occ| include_declaration || !occ.is_declaration)
                .map(|occ| Location {
                    file_id: occ.file_id,
                    range: occ.range,
                })
                .collect(),
        );
    }

    let (pkg, name, _) = build_targets::target_at_position(db, pos)?;
    let refs = build_targets::find_target_references(db, &pkg, &name);
    Some(
        refs.into_iter()
            .filter(|r| {
                include_declaration || r.kind != build_targets::TargetRefKind::DeclarationName
            })
            .map(|r| Location {
                file_id: r.file_id,
                range: r.range,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use starpls_hir::Fixture;

    use crate::Analysis;
    use crate::FilePosition;

    fn check_find_references(fixture: &str) {
        check_find_references_with_decl(fixture, true);
    }

    fn check_find_references_with_decl(fixture: &str, include_declaration: bool) {
        let (analysis, fixture) = Analysis::from_single_file_fixture(fixture);
        let references = analysis
            .snapshot()
            .find_references(
                fixture
                    .cursor_pos
                    .map(|(file_id, pos)| FilePosition { file_id, pos })
                    .unwrap(),
                include_declaration,
            )
            .unwrap()
            .unwrap();

        let mut actual_locations = references
            .into_iter()
            .map(|location| (location.file_id, location.range))
            .collect::<Vec<_>>();
        actual_locations.sort_by_key(|(_, range)| range.start());
        actual_locations.sort_by_key(|(file_id, _)| *file_id);

        assert_eq!(fixture.selected_ranges, actual_locations);
    }

    #[test]
    fn test_variable() {
        check_find_references(
            r#"
abc = 123
#^^

a$0bc
#^^
"#,
        );
    }

    #[test]
    fn test_variable_exclude_declaration() {
        check_find_references_with_decl(
            r#"
abc = 123

a$0bc
#^^
"#,
            false,
        );
    }

    #[test]
    fn test_variable_with_function_definition() {
        check_find_references(
            r#"
def foo():
    #^^
    pass

f$0oo()
#^^
"#,
        );
    }

    #[test]
    fn test_function_definition() {
        check_find_references(
            r#"
def f$0oo():
    #^^
    pass

foo()
#^^
"#,
        );
    }

    #[test]
    fn test_parameter() {
        check_find_references(
            r#"
def foo(
    a$0bc,
    #^^
):
    x = abc
        #^^
    return x + abc
               #^^
"#,
        );
    }

    #[test]
    fn test_load_item() {
        check_find_references(
            r#"
load("//:defs.bzl", "f$0oo")
                    #^^^^

foo()
#^^
"#,
        );
    }

    #[test]
    fn test_cross_file_find_references() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let defs_id = fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            "def my$0_fn():\n    pass\n",
        );
        let user1_id = fixture.add_file(
            &mut analysis.db,
            "//:user1.bzl",
            "load(\"//:defs.bzl\", \"my_fn\")\nmy_fn()\n",
        );
        let user2_id = fixture.add_file(
            &mut analysis.db,
            "//:user2.bzl",
            "load(\"//:defs.bzl\", aliased = \"my_fn\")\naliased()\n",
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);

        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let refs = analysis
            .snapshot()
            .find_references(pos, true)
            .unwrap()
            .unwrap();
        assert!(refs.iter().any(|l| l.file_id == defs_id));
        assert!(refs.iter().any(|l| l.file_id == user1_id));
        assert!(refs.iter().any(|l| l.file_id == user2_id));
    }

    #[test]
    fn test_redeclared_variable() {
        check_find_references(
            r#"
foo = 123
#^^
foo
#^^
foo = "abc"
#^^
f$0oo
#^^
"#,
        );
    }

    #[test]
    fn test_redeclared_function() {
        check_find_references(
            r#"
def foo():
    #^^
    pass
foo
#^^
foo = "abc"
#^^
f$0oo
#^^
"#,
        );
    }
}
