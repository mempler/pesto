use std::env;
use std::error;
use std::fmt::Write;
use std::fs;
use std::path::PathBuf;

use expect_test::ExpectFile;
use expect_test::expect_file;

use crate::StrStep;
use crate::StrWithTokens;
use crate::SyntaxKind;
use crate::grammar;
use crate::parse;
use crate::parse_with_limits;

fn check(input: &str, expected: ExpectFile) {
    let str_with_tokens = StrWithTokens::new(input);
    let output = parse(&str_with_tokens.to_input());

    // Render the parse tree, including trivia tokens.
    let mut buf = String::new();
    let mut indent = String::new();
    let mut errors = Vec::new();

    str_with_tokens.build_with_trivia(output, &mut |step| match step {
        StrStep::Start { kind } => {
            writeln!(buf, "{indent}{kind:?}").unwrap();
            indent.push_str("  ");
        }
        StrStep::Finish => {
            indent.pop();
            indent.pop();
        }
        StrStep::Token { kind, text, .. } => {
            writeln!(buf, "{indent}{kind:?} {text:?}").unwrap();
        }
        StrStep::Error { message, pos } => errors.push((message, pos)),
    });

    for (message, pos) in errors {
        writeln!(buf, "error {pos}: {message}").unwrap();
    }

    expected.assert_eq(&buf);
}

#[test]
fn test_parse_ok() {
    for test_case in collect_test_cases("test_data/ok").unwrap() {
        check(&test_case.input, expect_file![test_case.expect_file]);
    }
}

#[test]
fn test_parse_error() {
    for test_case in collect_test_cases("test_data/err").unwrap() {
        check(&test_case.input, expect_file![test_case.expect_file]);
    }
}

// Exercise the two limits independently with small, ordinary pieces of code.
fn check_nesting(text: &str, root: SyntaxKind, descent: usize, depth: usize, limited: bool) {
    let tokens = if root == SyntaxKind::MODULE {
        StrWithTokens::new(text)
    } else {
        StrWithTokens::new_for_type_comment(text)
    };
    let input = tokens.to_input();
    let output = if root == SyntaxKind::MODULE {
        parse_with_limits(&input, grammar::module, descent, depth)
    } else {
        parse_with_limits(&input, grammar::type_comment_body, descent, depth)
    };

    let mut stack = Vec::new();
    let mut source = String::new();
    let mut errors = Vec::new();
    let mut recovered = false;
    let mut saw_error_node = false;
    tokens.build_with_trivia(output, &mut |step| match step {
        StrStep::Start { kind } => {
            if stack.is_empty() {
                assert_eq!(kind, root);
            }
            saw_error_node |= kind == SyntaxKind::ERROR;
            stack.push(kind);
            assert!(stack.len() <= depth, "{text}");
        }
        StrStep::Finish => {
            stack.pop().unwrap();
        }
        StrStep::Token { text, .. } => {
            source.push_str(text);
            if text == "later" {
                recovered = stack.contains(&SyntaxKind::ASSIGN_STMT);
            }
        }
        StrStep::Error { message, .. } => errors.push(message),
    });
    assert!(stack.is_empty());
    assert_eq!(source, text);
    if root == SyntaxKind::MODULE {
        assert!(recovered, "{text}");
    }
    assert_eq!(errors.len(), usize::from(limited), "{text}: {errors:?}");
    assert_eq!(saw_error_node, limited);
    if limited {
        assert!(errors[0].contains("nesting"), "{errors:?}");
    }
}

#[test]
fn recursive_grammar_recovers_at_the_next_statement() {
    for statement in [
        "f(g(h(1)))",
        "not not not not not x",
        "a if b else c if d else e if f else g if h else i",
        "v: list[list[list[int]]] = []",
        "if a:\n    if b:\n        if c:\n            pass",
        "if a: pass\nelif b: pass\nelif c: pass\nelif d: pass\nelif e: pass",
    ] {
        let text = format!("{statement}\nlater = 1\n");
        check_nesting(&text, SyntaxKind::MODULE, 5, 32, true);
    }
    check_nesting(
        "def f():\n    f(g(h(1))); later = 1\n",
        SyntaxKind::MODULE,
        7,
        32,
        true,
    );
}

#[test]
fn type_comments_use_the_same_descent_limit() {
    for text in ["list[list[list[int]]]", "(x) -> (y) -> (z) -> int"] {
        check_nesting(text, SyntaxKind::TYPE_COMMENT_BODY, 5, 32, true);
    }
}

#[test]
fn forward_parents_respect_the_final_tree_depth() {
    for expression in [
        "a.b.c.d.e.f",
        "a + b + c + d + e + f",
        "x.f()[0].g().y",
        "build(x).map(y).make(z)",
    ] {
        let text = format!("{expression} # kept\nlater = 1\n");
        check_nesting(&text, SyntaxKind::MODULE, 32, 5, true);
    }
}

#[test]
fn nesting_limits_do_not_count_siblings() {
    check_nesting(
        "f(1, 2, 3, 4, 5, 6, 7, 8, 9)\nlater = 1\n",
        SyntaxKind::MODULE,
        6,
        5,
        false,
    );
    check_nesting(
        "A | B | C | D | E | F | G",
        SyntaxKind::TYPE_COMMENT_BODY,
        5,
        5,
        false,
    );
}

#[derive(Debug)]
struct TestCase {
    input: String,
    expect_file: PathBuf,
}

fn collect_test_cases(dir: &'static str) -> Result<Vec<TestCase>, Box<dyn error::Error>> {
    let mut test_cases = Vec::new();

    // Check for a test filter.
    let filter = env::var("TEST_FILTER").ok();

    #[cfg(bazel)]
    let root = {
        let r = runfiles::Runfiles::current()?;
        runfiles::rlocation!(r, "pesto/crates/pesto_parser")
            .ok_or("failed to locate pesto_parser runfiles directory")?
    };

    #[cfg(not(bazel))]
    let root = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string()),
    );

    // Determine the test data directory.
    let test_data_dir = root.join(dir);

    for entry in fs::read_dir(test_data_dir)? {
        let entry = entry?;
        let entry_path = entry.path();

        // Skip non-Starlark files.
        if entry_path.extension().unwrap_or_default() != "star" || {
            let file_type = entry.file_type()?;
            !(file_type.is_file() || file_type.is_symlink())
        } {
            continue;
        }

        // If a filter was specified, check if the test name (the base name of the file without the extension) matches it.
        let stripped = entry_path.with_extension("");
        let Some(test_name) = stripped.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(filter) = &filter
            && !test_name.contains(filter)
        {
            continue;
        }

        // For a Starlark source file `source.star`, the corresponding expect file is `source.rast`.
        let input = fs::read_to_string(&entry_path)?;
        let expect_file = stripped.with_extension("rast");

        test_cases.push(TestCase { input, expect_file });
    }

    Ok(test_cases)
}
