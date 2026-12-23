use memchr::memmem::Finder;
use pesto_common::Db;
use pesto_common::File;
use pesto_common::FileId;
use pesto_common::parse;
use pesto_hir::Name;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_syntax::SyntaxNode;
use pesto_syntax::T;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;
use pesto_syntax::match_ast;

use crate::Database;
use crate::FilePosition;
use crate::Location;
use crate::build_targets;
use crate::util::pick_best_token;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OccurrenceKind {
    Ident,
    LoadString { name_range: TextRange },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolOccurrence {
    pub(crate) file_id: FileId,
    pub(crate) range: TextRange,
    pub(crate) is_write: bool,
    pub(crate) is_declaration: bool,
    pub(crate) kind: OccurrenceKind,
}

impl SymbolOccurrence {
    fn load_string(file_id: FileId, item: &ast::LoadItem) -> Option<Self> {
        let token = ast::String::cast(match item {
            ast::LoadItem::Direct(item) => item.name()?,
            ast::LoadItem::Aliased(item) => item.name()?,
        })?;
        let (_, name_range) = token.value_and_range()?;
        Some(Self {
            file_id,
            range: token.syntax().text_range(),
            is_write: matches!(item, ast::LoadItem::Direct(_)),
            is_declaration: true,
            kind: OccurrenceKind::LoadString { name_range },
        })
    }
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

impl FindReferencesHandler<'_> {
    fn handle(mut self) -> Vec<SymbolOccurrence> {
        let name = self.name.clone();
        let finder = Finder::new(name.as_str());
        let syntax = self.sema.parse(self.file).syntax(self.sema.db);
        // The imported name can be escaped in the source. Follow the binding
        // to its declaration and reserve the byte search for identifiers.
        for def in &self.defs {
            if matches!(def, ScopeDef::LoadItem(_))
                && let Some(ptr) = def.syntax_node_ptr(self.sema.db)
                && ptr.file == self.file
                && let Some(item @ ast::LoadItem::Direct(_)) =
                    ptr.value.try_to_node(&syntax).and_then(ast::LoadItem::cast)
            {
                self.occurrences.extend(SymbolOccurrence::load_string(
                    self.file.id(self.sema.db),
                    &item,
                ));
            }
        }
        let offsets = finder
            .find_iter(self.file.contents(self.sema.db).as_bytes())
            .map(|index| {
                let offset: TextSize = index.try_into().unwrap();
                offset
            });

        for offset in offsets {
            let Some(token) = syntax
                .token_at_offset(offset)
                .find(|token| token.kind() == T![ident] && token.text() == self.name.as_str())
            else {
                continue;
            };
            let Some(parent) = token.parent() else {
                continue;
            };

            match_ast! {
                match parent {
                    ast::Name(name) => self.check_matches_name(name),
                    ast::NameRef(name_ref) => self.check_matches_name_ref(name_ref),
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
        } else if let Some(aliased) = ast::AliasedLoadItem::cast(parent)
            && aliased
                .alias()
                .is_some_and(|alias| alias.syntax() == node.syntax())
        {
            let load_item = ast::LoadItem::Aliased(aliased);
            if let Some(resolved) = self.sema.resolve_load_item(self.file, &load_item)
                && self.defs.contains(&ScopeDef::LoadItem(resolved))
            {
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
        for def in scope.resolve_name(&self.name) {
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

pub(crate) fn is_write_target(node: &SyntaxNode) -> bool {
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

fn is_exported_in_file(sema: &Semantics<'_>, file: File, name: &Name, defs: &[ScopeDef]) -> bool {
    if name.as_str().starts_with('_') {
        return false;
    }
    sema.scope_for_module(file)
        .exports()
        .any(|(exp_name, exp_def)| &exp_name == name && defs.contains(&exp_def))
}

fn collect_cross_file_occurrences(
    db: &Database,
    sema: &Semantics<'_>,
    def_file: File,
    symbol_name: &Name,
    include_aliased_local_refs: bool,
    out: &mut Vec<SymbolOccurrence>,
) {
    let def_file_id = def_file.id(db);
    let mut file_ids = db.workspace_index.importers(db, def_file_id);
    file_ids.dedup_by_key(|location| location.file_id);
    for location in file_ids {
        let other_id = location.file_id;
        if other_id == def_file_id {
            continue;
        }
        let Some(other_file) = db.get_file(other_id) else {
            continue;
        };
        if other_file.is_external(db) || !other_file.api_context(db).is_starlark() {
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
                let local_name = match &item {
                    ast::LoadItem::Direct(_) => symbol_name.clone(),
                    ast::LoadItem::Aliased(aliased) => {
                        out.extend(SymbolOccurrence::load_string(other_id, &item));
                        // References follow the local alias. Renaming the
                        // exported symbol leaves that binding unchanged.
                        if !include_aliased_local_refs {
                            continue;
                        }
                        let Some(alias) = aliased.alias() else {
                            continue;
                        };
                        Name::from_ast_name(alias)
                    }
                };
                let local_occs = FindReferencesHandler {
                    sema,
                    file: other_file,
                    name: local_name,
                    defs: vec![ScopeDef::LoadItem(resolved)],
                    occurrences: vec![],
                }
                .handle();
                out.extend(local_occs);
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
        let (_, range) = name_tok.value_and_range()?;
        let load_item = ast::LoadItem::Direct(direct);
        let resolved = sema.resolve_load_item(file, &load_item)?;
        let name = resolved.name(db);
        (name, range, vec![ScopeDef::LoadItem(resolved)], true)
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
    if cross_file
        && is_load_item_origin
        && let Some(ScopeDef::LoadItem(load_item)) =
            defs.iter().find(|d| matches!(d, ScopeDef::LoadItem(_)))
        && let Some(origin_def) = sema.def_for_load_item(load_item)
        && let Some(ptr) = origin_def.syntax_node_ptr(db)
    {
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
    if let Some(file) = db.get_file(pos.file_id) {
        match file.api_context(db) {
            pesto_bazel::APIContext::Bazelrc => {
                return crate::bazelrc::find_references(db, pos, include_declaration);
            }
            pesto_bazel::APIContext::Bazeliskrc => return None,
            _ => {}
        }
    }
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
    let refs = build_targets::find_target_references(db, pos.file_id, &pkg, &name);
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
    use pesto_hir::Fixture;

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
    fn escaped_load_references_include_direct_and_aliased_bindings_once() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = Fixture::new(&mut analysis.db);
        let defs = fixture.add_file(&mut analysis.db, "//:defs.bzl", "def foo():\n    pass\n");
        let direct = fixture.add_file(
            &mut analysis.db,
            "//:direct.bzl",
            "load('//:defs.bzl', 'f$0\\x6fo')\nfoo()\ndef f(foo):\n    return foo\n",
        );
        let alias = fixture.add_file(
            &mut analysis.db,
            "//:alias.bzl",
            "load('//:defs.bzl', local = 'f\\x6fo')\nlocal()\n",
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let (file_id, pos) = fixture.cursor_pos.unwrap();
        let snapshot = analysis.snapshot();
        let references = |include_declaration| {
            let mut locations = snapshot
                .find_references(FilePosition { file_id, pos }, include_declaration)
                .unwrap()
                .unwrap();
            locations.sort_by_key(|loc| (loc.file_id, loc.range.start()));
            locations
                .into_iter()
                .map(|loc| {
                    let src = snapshot.file_contents(loc.file_id).unwrap().unwrap();
                    (loc.file_id, &src[std::ops::Range::<usize>::from(loc.range)])
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(references(false), [(direct, "foo"), (alias, "local")]);
        assert_eq!(
            references(true),
            [
                (defs, "foo"),
                (direct, r"'f\x6fo'"),
                (direct, "foo"),
                (alias, "local"),
                (alias, r"'f\x6fo'"),
                (alias, "local"),
            ]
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
