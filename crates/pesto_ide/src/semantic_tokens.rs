use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_hir::Name;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::SyntaxNode;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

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
}

pub mod semantic_token_modifier {
    pub const DECLARATION: u32 = 1 << 0;
    pub const READONLY: u32 = 1 << 1;
    pub const DEFAULT_LIBRARY: u32 = 1 << 2;
    pub const DEPRECATED: u32 = 1 << 3;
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

fn classify_type_and_def(name: &str, def: &ScopeDef, ty: &Type) -> (SemanticTokenType, u32) {
    let mut modifiers = 0;
    if !def.is_user_defined() {
        modifiers |= semantic_token_modifier::DEFAULT_LIBRARY;
    }
    if is_screaming_snake(name) {
        modifiers |= semantic_token_modifier::READONLY;
    }

    let token_type = match def {
        ScopeDef::Parameter(_) => SemanticTokenType::Parameter,
        ScopeDef::Callable(_) if ty.is_provider() => SemanticTokenType::Type,
        ScopeDef::Callable(_) if ty.is_macro_or_rule() || ty.is_subrule() => {
            SemanticTokenType::Macro
        }
        ScopeDef::Callable(_) => SemanticTokenType::Function,
        _ if ty.is_provider() => SemanticTokenType::Type,
        _ if ty.is_macro_or_rule() || ty.is_subrule() => SemanticTokenType::Macro,
        _ if ty.is_builtin_namespace() => SemanticTokenType::Namespace,
        _ if ty.is_callable() => SemanticTokenType::Function,
        _ => SemanticTokenType::Variable,
    };

    (token_type, modifiers)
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
    let parse = sema.parse(file);
    let root = parse.syntax(db);
    let mut tokens = Vec::new();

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
                    let (token_type, mut modifiers) = sema
                        .resolve_load_item(file, &ast::LoadItem::Aliased(aliased))
                        .and_then(|item| sema.def_for_load_item(&item))
                        .map_or((SemanticTokenType::Variable, 0), |def| {
                            let ty = def.ty(db);
                            classify_type_and_def(name_str, &def, &ty)
                        });
                    modifiers |= semantic_token_modifier::DECLARATION;
                    tokens.push(SemanticToken {
                        range: tok_range,
                        token_type,
                        modifiers,
                    });
                }
            } else if let Some(dot) = ast::DotExpr::cast(parent.clone()) {
                let token_type = sema.type_of_expr(file, &ast::Expression::Dot(dot)).map_or(
                    SemanticTokenType::Property,
                    |ty| {
                        if ty.is_provider() {
                            SemanticTokenType::Type
                        } else if ty.is_macro_or_rule() || ty.is_subrule() {
                            SemanticTokenType::Macro
                        } else if ty.is_callable() {
                            SemanticTokenType::Function
                        } else {
                            SemanticTokenType::Property
                        }
                    },
                );
                tokens.push(SemanticToken {
                    range: tok_range,
                    token_type,
                    modifiers: 0,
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
            let name_str = name_tok.text();
            let name = Name::from_ast_name_ref(name_ref.clone());
            let expr = ast::Expression::Name(name_ref);
            let Some(scope) = sema.scope_for_expr(file, &expr) else {
                continue;
            };
            let Some(def) = scope.resolve_name(&name).into_iter().next() else {
                continue;
            };
            let ty = sema.type_of_expr(file, &expr).unwrap_or_else(|| def.ty(db));
            let (token_type, mut modifiers) = classify_type_and_def(name_str, &def, &ty);
            if is_declaration(expr.syntax()) {
                modifiers |= semantic_token_modifier::DECLARATION;
            }
            tokens.push(SemanticToken {
                range: tok_range,
                token_type,
                modifiers,
            });
        }
    }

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
        assert_eq!(classifications("FooInfo"), [(Type, DECLARATION), (Type, 0)]);
        assert_eq!(
            classifications("my_macro"),
            [(Macro, DECLARATION), (Macro, 0)]
        );
    }
}
