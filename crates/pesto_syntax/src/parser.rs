use std::marker::PhantomData;

use pesto_parser::StrStep;
use pesto_parser::StrWithTokens;
use pesto_parser::SyntaxKind::*;
use pesto_parser::parse;
use pesto_parser::parse_type_list;
use rowan::GreenNode;
use rowan::GreenNodeBuilder;
use rowan::Language;
use rowan::TextRange;
use rowan::TextSize;
use rowan::ast::AstNode;

use crate::LineIndex;
use crate::Module;
use crate::StarlarkLanguage;
use crate::SyntaxNode;

const TYPE_COMMENT_PREFIX_STR: &str = "# type: ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub message: String,
    pub range: TextRange,
}

/// The result of parsing a Starlark module and constructing a Rowan syntax tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseTree<T> {
    green: GreenNode,
    _ty: PhantomData<fn() -> T>,
}

impl<T> ParseTree<T> {
    fn new(green: GreenNode) -> Self {
        Self {
            green,
            _ty: PhantomData,
        }
    }

    pub fn syntax(&self) -> SyntaxNode {
        SyntaxNode::new_root(self.green.clone())
    }
}

impl<T: AstNode<Language = StarlarkLanguage>> ParseTree<T> {
    pub fn tree(&self) -> T {
        T::cast(self.syntax()).unwrap()
    }
}

pub fn parse_module(input: &str, errors_sink: &mut dyn FnMut(SyntaxError)) -> ParseTree<Module> {
    let str_with_tokens = StrWithTokens::new(input);
    let output = parse(&str_with_tokens.to_input());
    let mut builder = GreenNodeBuilder::new();

    add_lexer_errors(&str_with_tokens, 0, errors_sink);

    str_with_tokens.build_with_trivia(output, &mut |str_step| match str_step {
        StrStep::Start { kind } => {
            builder.start_node(StarlarkLanguage::kind_to_raw(kind));
        }
        StrStep::Finish => {
            builder.finish_node();
        }
        StrStep::Token { kind, text, pos } => {
            if kind == COMMENT && text.starts_with(TYPE_COMMENT_PREFIX_STR) {
                build_type_comment(
                    &mut builder,
                    text,
                    str_with_tokens.token_pos(pos) as usize,
                    errors_sink,
                );
                return;
            }
            builder.token(StarlarkLanguage::kind_to_raw(kind), text);
        }
        StrStep::Error { message, pos } => {
            let token_pos = str_with_tokens.token_pos(pos);
            errors_sink(SyntaxError {
                message,
                range: TextRange::new(TextSize::new(token_pos), TextSize::new(token_pos)),
            });
        }
    });

    let green_node = builder.finish();

    // The root of the parse tree must always be a `Module`.
    assert_eq!(green_node.kind(), StarlarkLanguage::kind_to_raw(MODULE));

    ParseTree::new(green_node)
}

fn build_type_comment(
    builder: &mut GreenNodeBuilder<'_>,
    text: &str,
    text_start: usize,
    errors_sink: &mut dyn FnMut(SyntaxError),
) {
    builder.start_node(StarlarkLanguage::kind_to_raw(TYPE_COMMENT));
    builder.token(
        StarlarkLanguage::kind_to_raw(TYPE_COMMENT_PREFIX),
        TYPE_COMMENT_PREFIX_STR,
    );

    let str_with_tokens =
        StrWithTokens::new_for_type_comment(&text[TYPE_COMMENT_PREFIX_STR.len()..]);
    let output = parse_type_list(&str_with_tokens.to_input());
    let base = (text_start + TYPE_COMMENT_PREFIX_STR.len()) as u32;
    add_lexer_errors(&str_with_tokens, base, errors_sink);

    str_with_tokens.build_with_trivia(output, &mut |str_step| match str_step {
        StrStep::Start { kind } => builder.start_node(StarlarkLanguage::kind_to_raw(kind)),
        StrStep::Finish => builder.finish_node(),
        StrStep::Token { kind, text, .. } => {
            builder.token(StarlarkLanguage::kind_to_raw(kind), text);
        }
        StrStep::Error { message, pos } => {
            let offset = (base + str_with_tokens.token_pos(pos)).into();
            errors_sink(SyntaxError {
                message,
                range: TextRange::new(offset, offset),
            });
        }
    });

    builder.finish_node();
}

fn add_lexer_errors(
    str_with_tokens: &StrWithTokens<'_>,
    base: u32,
    errors_sink: &mut dyn FnMut(SyntaxError),
) {
    for lexer_error in str_with_tokens.lexer_errors() {
        errors_sink(SyntaxError {
            message: lexer_error.message.to_string(),
            range: TextRange::new(
                TextSize::new(base + lexer_error.start as u32),
                TextSize::new(base + lexer_error.end as u32),
            ),
        });
    }
}

pub fn line_index(input: &str) -> LineIndex {
    LineIndex::new(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_strings_keep_their_source_offsets() {
        use crate::ast::AstToken;
        for (literal, decoded, offset) in [
            (r#""a\x62c""#, "abc", 1),
            (r#"r'a\x62c'"#, r"a\x62c", 2),
            ("'''🌱\nabc'''", "🌱\nabc", 3),
            ("r\"\"\"🌱\"\"\"", "🌱", 4),
            ("''", "", 1),
        ] {
            let source = format!("value = {literal}");
            let tree = parse_module(&source, &mut |e| panic!("{e:?}"));
            let token = crate::ast::String::cast(tree.syntax().last_token().unwrap()).unwrap();
            let (value, start) = token.value_and_offset().unwrap();
            assert_eq!(value.as_ref(), decoded);
            assert_eq!(start, offset);
            let (decoded_value, range) = token.value_and_range().unwrap();
            assert_eq!(decoded_value, value);
            assert_eq!(Some(range), token.content_range());
            let quotes = if offset >= 3 { 3 } else { 1 };
            assert_eq!(
                &source[range],
                &literal[offset as usize..literal.len() - quotes]
            );
        }
    }

    #[test]
    fn incomplete_strings_have_a_completion_range_but_no_value() {
        use crate::ast::AstToken;
        for (literal, content) in [
            ("'", ""),
            (r#"r":tool"#, ":tool"),
            ("'''//pkg:foo", "//pkg:foo"),
            (r#""a\""#, r#"a\""#),
        ] {
            let tree = parse_module(literal, &mut |_| {});
            let token = crate::ast::String::cast(tree.syntax().last_token().unwrap()).unwrap();
            assert!(token.value_and_range().is_none());
            assert_eq!(&literal[token.content_range().unwrap()], content);
        }
    }

    #[test]
    fn editing_prefixes_preserves_input_and_recovers_after_load() {
        for source in [
            "x = 1; load(\":lib.bzl\", \"y\")\n",
            "def f(): load(\":lib.bzl\", \"y\")\n",
            "load(\":a.bzl\", b = \"x\")\nfilegroup(name = \"é\", srcs = [\":x\"])\n",
            "def f(x):\n    for i in [x, x]:\n        print(i)\n",
            "x = 'unterminated\n",
        ] {
            let input = format!("{source}after = 42\n");
            for (end, _) in input.char_indices() {
                let prefix = &input[..end];
                let tree = parse_module(prefix, &mut |err| {
                    assert!(usize::from(err.range.end()) <= end, "{prefix:?} {err:?}");
                });
                assert_eq!(tree.syntax().to_string(), prefix);
            }
            let tree = parse_module(&input, &mut |_| {});
            assert!(
                tree.syntax()
                    .children()
                    .any(|node| node.kind() == ASSIGN_STMT && node.to_string() == "after = 42"),
                "{tree:?}"
            );
        }
    }

    #[test]
    fn type_comment_lexer_errors_have_file_offsets() {
        let input = "# café\ndef f():\n    # type: (\"abc) -> int\n    pass\n";
        let mut errors = Vec::new();
        parse_module(input, &mut |err| errors.push(err));
        let quote = input.find('"').unwrap();
        assert!(
            errors
                .iter()
                .any(|err| usize::from(err.range.start()) == quote && !err.range.is_empty()),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .all(|err| usize::from(err.range.start()) >= quote),
            "{errors:?}"
        );
    }
}
