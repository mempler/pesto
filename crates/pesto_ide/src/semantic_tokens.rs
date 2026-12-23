use pesto_common::Db as _;
use pesto_common::File;
use pesto_common::FileId;
use pesto_hir::BuiltinTarget;
use pesto_hir::Name;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::SyntaxNode;
use pesto_syntax::SyntaxToken;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use rustc_hash::FxHashSet;

use crate::Database;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SemanticTokenType {
    Function = 0,
    Parameter = 1,
    Variable = 2,
    Property = 3,
    Type = 4,
    Macro = 5,
    Namespace = 6,
    Method = 7,
    Keyword = 8,
}

pub mod semantic_token_modifier {
    pub const DECLARATION: u32 = 1 << 0;
    pub const READONLY: u32 = 1 << 1;
    pub const DEFAULT_LIBRARY: u32 = 1 << 2;
    pub const DEPRECATED: u32 = 1 << 3;
    pub const BAZEL_RULE: u32 = 1 << 4;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticToken {
    pub range: TextRange,
    pub token_type: SemanticTokenType,
    pub modifiers: u32,
}

// LSP range requests return whole tokens with a nonempty intersection.
// TextRange::intersect also returns Some for touching endpoints.
pub(crate) fn in_range(token: TextRange, filter: Option<TextRange>) -> bool {
    !token.is_empty()
        && filter.is_none_or(|range| token.intersect(range).is_some_and(|r| !r.is_empty()))
}

fn is_declaration(node: &SyntaxNode) -> bool {
    if !crate::find_references::is_write_target(node) {
        return false;
    }
    // Augmented assignment updates an existing binding.
    node.parent()
        .and_then(ast::AssignStmt::cast)
        .is_none_or(|assign| matches!(assign.assign_op_info(), Some((_, ast::AssignOp::Normal))))
}

fn is_screaming_snake(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut has_upper = false;
    for ch in name.chars() {
        if ch.is_ascii_uppercase() {
            has_upper = true;
        } else if !ch.is_ascii_digit() && ch != '_' {
            return false;
        }
    }
    has_upper
}

fn is_callee(node: &SyntaxNode) -> bool {
    node.parent()
        .and_then(ast::CallExpr::cast)
        .and_then(|call| call.callee())
        .is_some_and(|callee| callee.syntax() == node)
}

enum Symbol<'a> {
    Binding(&'a ScopeDef),
    Member,
}

// Keep one small batch of typed tokens. Declarations and keywords can be
// emitted immediately. Only resolved bindings and member accesses need HIR.
struct PendingToken {
    range: TextRange,
    name: SyntaxToken,
    expr: ast::Expression,
    binding: Option<ScopeDef>,
}

struct Classifier<'a> {
    db: &'a Database,
    native_rules: FxHashSet<&'a str>,
}

impl<'a> Classifier<'a> {
    fn new(db: &'a Database) -> Self {
        // Bazel lists native rules as ordinary functions in the builtin environment.
        let native_rules = db
            .builtin_defs
            .get()
            .into_iter()
            .flat_map(|defs| &defs.rules(db).global)
            .map(|rule| rule.name.as_str())
            .collect();
        Self { db, native_rules }
    }

    fn is_native_rule(&self, symbol: Symbol<'_>, name: &str, ty: &Type) -> bool {
        if !ty.is_function() || !self.native_rules.contains(name) {
            return false;
        }
        // Only a builtin global or a method on native can be a native rule.
        match symbol {
            Symbol::Binding(def) => !def.is_user_defined(),
            Symbol::Member => matches!(
                ty.builtin_type_target(self.db),
                Some(BuiltinTarget::Type { name, .. }) if name == "native"
            ),
        }
    }

    fn flush(&self, file: File, pending: &mut Vec<PendingToken>, tokens: &mut Vec<SemanticToken>) {
        if pending.is_empty() {
            return;
        }
        let types = Semantics::new(self.db).types_of_exprs(file, pending.iter().map(|t| &t.expr));
        for (token, ty) in pending.drain(..).zip(types) {
            let expr = token.expr.syntax();
            let name = token.name.text();
            let (token_type, modifiers) = if let Some(def) = token.binding {
                let ty = ty.unwrap_or_else(|| def.ty(self.db));
                let (kind, mut flags) = self.classify(Symbol::Binding(&def), name, &ty, Some(expr));
                if is_declaration(expr) {
                    flags |= semantic_token_modifier::DECLARATION;
                }
                (kind, flags)
            } else {
                ty.map_or((SemanticTokenType::Property, 0), |ty| {
                    self.classify(Symbol::Member, name, &ty, Some(expr))
                })
            };
            tokens.push(SemanticToken {
                range: token.range,
                token_type,
                modifiers,
            });
        }
    }

    fn classify(
        &self,
        symbol: Symbol<'_>,
        name: &str,
        ty: &Type,
        expr: Option<&SyntaxNode>,
    ) -> (SemanticTokenType, u32) {
        use SemanticTokenType::*;
        use semantic_token_modifier::BAZEL_RULE;
        use semantic_token_modifier::DEFAULT_LIBRARY;
        use semantic_token_modifier::READONLY;

        let (value, callable, builtin) = match symbol {
            Symbol::Binding(ScopeDef::Parameter(_)) => return (Parameter, 0),
            Symbol::Binding(def) => (Variable, Function, !def.is_user_defined()),
            Symbol::Member => (
                Property,
                Method,
                ty.is_function() && !ty.is_user_defined_function(),
            ),
        };
        let mut modifiers = if builtin { DEFAULT_LIBRARY } else { 0 };
        let kind = if ty.is_provider_constructor() {
            Type
        } else if ty.is_rule() || ty.is_subrule() || self.is_native_rule(symbol, name, ty) {
            modifiers |= BAZEL_RULE;
            Function
        } else if ty.is_macro() {
            Macro
        } else if builtin && ty.is_builtin_namespace() {
            Namespace
        } else if ty.is_callable() || (ty.is_unknown_or_any() && expr.is_some_and(is_callee)) {
            // An unavailable external load still has call syntax. Do not guess its rule kind.
            callable
        } else {
            if value == Variable && is_screaming_snake(name) {
                modifiers |= READONLY;
            }
            value
        };
        (kind, modifiers)
    }
}

pub(crate) fn semantic_tokens(
    db: &Database,
    file_id: FileId,
    range: Option<TextRange>,
) -> Option<Vec<SemanticToken>> {
    let file = db.get_file(file_id)?;
    match file.api_context(db) {
        pesto_bazel::APIContext::Bazelrc => {
            return crate::bazelrc::semantic_tokens(db, file_id, range);
        }
        pesto_bazel::APIContext::Bazeliskrc => {
            return crate::bazeliskrc::semantic_tokens(db, file_id, range);
        }
        _ => {}
    }
    let sema = Semantics::new(db);
    let classifier = Classifier::new(db);
    let parse = sema.parse(file);
    let root = parse.syntax(db);
    let mut tokens = Vec::new();
    let mut pending = Vec::new();

    for node in root.descendants() {
        if !in_range(node.text_range(), range) {
            continue;
        }

        if let Some(name) = ast::Name::cast(node.clone()) {
            let Some(parent) = name.syntax().parent() else {
                continue;
            };
            let Some(name_tok) = name.name() else {
                continue;
            };
            let name_str = name_tok.text();
            let tok_range = name.syntax().text_range();

            if ast::DefStmt::can_cast(parent.kind()) {
                tokens.push(SemanticToken {
                    range: tok_range,
                    token_type: SemanticTokenType::Function,
                    modifiers: semantic_token_modifier::DECLARATION,
                });
            } else if ast::Parameter::can_cast(parent.kind()) {
                tokens.push(SemanticToken {
                    range: tok_range,
                    token_type: SemanticTokenType::Parameter,
                    modifiers: semantic_token_modifier::DECLARATION,
                });
            } else if let Some(aliased) = ast::AliasedLoadItem::cast(parent.clone()) {
                if aliased.alias().is_some_and(|a| a.syntax() == name.syntax()) {
                    // Alias resolution can itself infer types. Preserve query order.
                    classifier.flush(file, &mut pending, &mut tokens);
                    let (token_type, mut modifiers) = sema
                        .resolve_load_item(file, &ast::LoadItem::Aliased(aliased))
                        .and_then(|item| sema.def_for_load_item(&item))
                        .map_or((SemanticTokenType::Variable, 0), |def| {
                            let ty = def.ty(db);
                            classifier.classify(Symbol::Binding(&def), name_str, &ty, None)
                        });
                    modifiers |= semantic_token_modifier::DECLARATION;
                    tokens.push(SemanticToken {
                        range: tok_range,
                        token_type,
                        modifiers,
                    });
                }
            } else if let Some(dot) = ast::DotExpr::cast(parent.clone()) {
                pending.push(PendingToken {
                    range: tok_range,
                    name: name_tok,
                    expr: ast::Expression::Dot(dot),
                    binding: None,
                });
            } else if ast::KeywordArgument::can_cast(parent.kind()) {
                tokens.push(SemanticToken {
                    range: tok_range,
                    token_type: SemanticTokenType::Parameter,
                    modifiers: 0,
                });
            }
        } else if let Some(name_ref) = ast::NameRef::cast(node) {
            let tok_range = name_ref.syntax().text_range();
            let Some(name_tok) = name_ref.name() else {
                continue;
            };
            let name = Name::from_ast_name_ref(name_ref.clone());
            let expr = ast::Expression::Name(name_ref);
            let Some(scope) = sema.scope_for_expr(file, &expr) else {
                continue;
            };
            let Some(def) = scope.resolve_name(&name).into_iter().next() else {
                continue;
            };
            pending.push(PendingToken {
                range: tok_range,
                name: name_tok,
                expr,
                binding: Some(def),
            });
        }
        if pending.len() == 64 {
            classifier.flush(file, &mut pending, &mut tokens);
        }
    }
    classifier.flush(file, &mut pending, &mut tokens);

    tokens.sort_by_key(|t| (t.range.start(), t.range.end()));
    let mut deduped: Vec<SemanticToken> = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if deduped
            .last()
            .is_some_and(|prev| tok.range.start() < prev.range.end())
        {
            continue;
        }
        deduped.push(tok);
    }

    Some(deduped)
}

#[cfg(test)]
mod tests {
    use super::SemanticTokenType;
    use super::semantic_token_modifier;
    use crate::Analysis;

    #[test]
    fn token_types_are_inferred_in_bounded_batches_only_inside_the_range() {
        use pesto_syntax::TextRange;

        use super::SemanticTokenType::*;

        let code = format!("x = \"😀\"\r\n{}", "len(x.strip())\r\n".repeat(66));
        let (analysis, fixture) = Analysis::from_single_file_fixture(&code);
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let snapshot = analysis.snapshot();
        let queries = || {
            analysis
                .inference_stats()
                .split_whitespace()
                .find_map(|field| field.strip_prefix("queries="))
                .unwrap()
                .parse::<usize>()
                .unwrap()
        };
        let start = code.rfind("len").unwrap() as u32;
        // Intersect just the ends of the first and last names in one line.
        let range = TextRange::new((start + 2).into(), (start + 7).into());
        let before = queries();
        let last = snapshot.semantic_tokens(id, Some(range)).unwrap().unwrap();
        let after_range = queries();
        let full = snapshot.semantic_tokens(id, None).unwrap().unwrap();
        let after_full = queries();
        let warm = snapshot.semantic_tokens(id, None).unwrap().unwrap();
        assert_eq!(full, warm);
        assert_eq!(full.len(), 199);
        assert_eq!(last, full[196..]);
        for line in full[1..].as_chunks::<3>().0 {
            let actual: Vec<_> = line
                .iter()
                .map(|t| (&code[std::ops::Range::<usize>::from(t.range)], t.token_type))
                .collect();
            assert_eq!(
                actual,
                [("len", Function), ("x", Variable), ("strip", Method)]
            );
        }
        assert_eq!(
            (
                after_range - before,
                after_full - after_range,
                queries() - after_full
            ),
            (1, 4, 4)
        );
    }

    #[test]
    fn semantic_tokens_augmented_assignment_is_not_a_declaration() {
        let code = "def f():\n    total = 0\n    total += 1\n    return total\n";
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let tokens = analysis
            .snapshot()
            .semantic_tokens(id, None)
            .unwrap()
            .unwrap();
        let declarations: Vec<_> = tokens
            .iter()
            .filter(|t| &code[std::ops::Range::<usize>::from(t.range)] == "total")
            .map(|t| t.modifiers & semantic_token_modifier::DECLARATION != 0)
            .collect();
        assert_eq!(declarations, [true, false, false]);
    }

    #[test]
    fn test_semantic_tokens_basic() {
        let code = r#"
MY_CONST = 42

def helper(param):
    return len(param) + MY_CONST

helper(param = 1)
"#;
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let file_id = *fixture.path_to_file_id.values().next().unwrap();
        let tokens = analysis
            .snapshot()
            .semantic_tokens(file_id, None)
            .unwrap()
            .unwrap();

        let text_of = |r: pesto_syntax::TextRange| {
            let s: usize = r.start().into();
            let e: usize = r.end().into();
            &code[s..e]
        };

        let found_const = tokens
            .iter()
            .find(|t| text_of(t.range) == "MY_CONST")
            .unwrap();
        assert_eq!(found_const.token_type, SemanticTokenType::Variable);
        assert_ne!(found_const.modifiers & semantic_token_modifier::READONLY, 0);

        let found_helper = tokens
            .iter()
            .find(|t| text_of(t.range) == "helper")
            .unwrap();
        assert_eq!(found_helper.token_type, SemanticTokenType::Function);
        assert_ne!(
            found_helper.modifiers & semantic_token_modifier::DECLARATION,
            0
        );

        let found_param = tokens.iter().find(|t| text_of(t.range) == "param").unwrap();
        assert_eq!(found_param.token_type, SemanticTokenType::Parameter);

        let found_len = tokens.iter().find(|t| text_of(t.range) == "len").unwrap();
        assert_eq!(found_len.token_type, SemanticTokenType::Function);
        assert_ne!(
            found_len.modifiers & semantic_token_modifier::DEFAULT_LIBRARY,
            0
        );
    }

    #[test]
    fn semantic_tokens_ranges_are_half_open() {
        let code = "x = \"😀\" + len(\"a\")\r\ny = len(x)\r\n";
        let (analysis, fixture) = Analysis::from_single_file_fixture(code);
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let snapshot = analysis.snapshot();
        let full = snapshot.semantic_tokens(id, None).unwrap().unwrap();
        assert!(
            full.windows(2)
                .all(|pair| pair[0].range.end() <= pair[1].range.start())
        );
        let start = code.rfind("len").unwrap() as u32;
        let query = |a: u32, b: u32| {
            let range = pesto_syntax::TextRange::new(a.into(), b.into());
            snapshot.semantic_tokens(id, Some(range)).unwrap().unwrap()
        };
        let builtin = full
            .iter()
            .find(|t| t.range.start() == start.into())
            .unwrap();
        assert_eq!(query(start + 1, start + 2), std::slice::from_ref(builtin));
        assert!(query(start + 1, start + 1).is_empty());
        // The parentheses touch both the function and its argument.
        assert!(query(start + 3, start + 4).is_empty());
    }

    #[test]
    fn semantic_tokens_distinguish_rule_calls_from_variables() {
        use pesto_test_util::FixtureType;
        use pesto_test_util::make_test_builtins;

        use super::SemanticTokenType::*;
        use super::semantic_token_modifier::BAZEL_RULE;
        use super::semantic_token_modifier::DECLARATION;
        use super::semantic_token_modifier::DEFAULT_LIBRARY;

        let code = r#"load("@offline//:defs.bzl", "rust_binary")
def impl(ctx):
    return []
local_rule = rule(implementation = impl)
local_rule(name = "local")
local_repo = repository_rule(implementation = impl)
helper = subrule(implementation = impl)
tools = struct(run = local_rule)
tools.run(name = "member")
rust_binary(name = "loaded")
saved = rust_binary
native_rule(name = "global")
native.native_rule(name = "builtin")
handle = native
def shadow(native_rule, ARG):
    return native_rule(ARG), ARG.member(), ARG.value
invalid = 1
invalid()
"#;
        let (mut analysis, fixture) = Analysis::from_single_file_fixture(code);
        analysis.set_builtin_defs(
            make_test_builtins(
                vec!["rule", "struct", "repository_rule", "subrule"],
                vec![("native", "native")],
                vec![FixtureType::new("native", vec![], vec![])],
            ),
            make_test_builtins(vec!["native_rule"], Vec::<(&str, &str)>::new(), vec![]),
        );
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let tokens = analysis
            .snapshot()
            .semantic_tokens(id, None)
            .unwrap()
            .unwrap();
        let occurrences = |name: &str| {
            tokens
                .iter()
                .filter(|t| &code[std::ops::Range::<usize>::from(t.range)] == name)
                .map(|t| (t.token_type, t.modifiers))
                .collect::<Vec<_>>()
        };
        assert_eq!(occurrences("rust_binary"), [(Function, 0), (Variable, 0)]);
        assert_eq!(occurrences("rule"), [(Function, DEFAULT_LIBRARY)]);
        assert_eq!(occurrences("handle"), [(Variable, DECLARATION)]);
        assert_eq!(
            occurrences("ARG"),
            [
                (Parameter, DECLARATION),
                (Parameter, 0),
                (Parameter, 0),
                (Parameter, 0)
            ]
        );
        assert_eq!(
            occurrences("invalid"),
            [(Variable, DECLARATION), (Variable, 0)]
        );
        assert_eq!(occurrences("value"), [(Property, 0)]);
        assert_eq!(occurrences("member"), [(Method, 0)]);
        assert_eq!(
            occurrences("local_rule"),
            [
                (Function, DECLARATION | BAZEL_RULE),
                (Function, BAZEL_RULE),
                (Function, BAZEL_RULE)
            ]
        );
        for name in ["local_repo", "helper"] {
            assert_eq!(occurrences(name), [(Function, DECLARATION | BAZEL_RULE)]);
        }
        assert_eq!(occurrences("run"), [(Parameter, 0), (Function, BAZEL_RULE)]);
        assert_eq!(
            occurrences("native_rule"),
            [
                (Function, DEFAULT_LIBRARY | BAZEL_RULE),
                (Function, DEFAULT_LIBRARY | BAZEL_RULE),
                (Parameter, DECLARATION),
                (Parameter, 0)
            ]
        );
    }

    #[test]
    fn semantic_tokens_keep_loaded_rule_aliases_and_range_requests_consistent() {
        use super::semantic_token_modifier::BAZEL_RULE;
        use super::semantic_token_modifier::DECLARATION;
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "//:defs.bzl",
            "def impl(ctx):\n    return []\nimage = rule(implementation = impl)\n",
        );
        let text = "load('//:defs.bzl', local = 'image')\nlocal(name = 'disk')\n";
        let id = fixture.add_file(&mut analysis.db, "//:BUILD", text);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        analysis.set_builtin_defs(
            pesto_test_util::make_test_builtins(vec!["rule"], Vec::<(&str, &str)>::new(), vec![]),
            pesto_bazel::Builtins::default(),
        );
        let snap = analysis.snapshot();
        let full = snap.semantic_tokens(id, None).unwrap().unwrap();
        let aliases: Vec<_> = full
            .iter()
            .filter(|t| &text[std::ops::Range::<usize>::from(t.range)] == "local")
            .collect();
        assert_eq!(aliases.len(), 2);
        for (alias, flags) in aliases
            .into_iter()
            .zip([DECLARATION | BAZEL_RULE, BAZEL_RULE])
        {
            assert_eq!(alias.token_type, SemanticTokenType::Function);
            assert_eq!(alias.modifiers, flags);
            let one = snap
                .semantic_tokens(id, Some(alias.range))
                .unwrap()
                .unwrap();
            assert_eq!(one, std::slice::from_ref(alias));
        }
    }

    #[test]
    fn semantic_tokens_bazel_declarations_and_references() {
        use super::SemanticTokenType::*;
        use super::semantic_token_modifier::DECLARATION;
        use super::semantic_token_modifier::DEFAULT_LIBRARY;
        let code = r#"FooInfo = provider(fields = ["field"])
obj = FooInfo(field = 1)
def _impl(ctx):
    return len(ctx.field)
my_macro = macro(implementation = _impl, attrs = {})
my_macro(name = "example")
obj.field
"#;
        let (mut analysis, fixture) = Analysis::from_single_file_fixture(code);
        analysis.set_builtin_defs(
            pesto_test_util::make_test_builtins(
                vec!["provider", "macro"],
                Vec::<(&str, &str)>::new(),
                Vec::new(),
            ),
            pesto_bazel::Builtins::default(),
        );
        let id = *fixture.path_to_file_id.values().next().unwrap();
        let tokens = analysis
            .snapshot()
            .semantic_tokens(id, None)
            .unwrap()
            .unwrap();
        let classifications = |name: &str| {
            tokens
                .iter()
                .filter(|t| &code[std::ops::Range::<usize>::from(t.range)] == name)
                .map(|t| (t.token_type, t.modifiers))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            classifications("ctx"),
            [(Parameter, DECLARATION), (Parameter, 0)]
        );
        assert_eq!(classifications("len"), [(Function, DEFAULT_LIBRARY)]);
        assert_eq!(
            classifications("field"),
            [(Parameter, 0), (Property, 0), (Property, 0)]
        );
        assert_eq!(
            classifications("obj"),
            [(Variable, DECLARATION), (Variable, 0)]
        );
        assert_eq!(classifications("FooInfo"), [(Type, DECLARATION), (Type, 0)]);
        assert_eq!(
            classifications("my_macro"),
            [(Macro, DECLARATION), (Macro, 0)]
        );
    }
}
