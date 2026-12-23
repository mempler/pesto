use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_syntax::ast::AssignStmt;
use pesto_syntax::ast::AstNode;

use crate::DisplayWithDb;
use crate::Semantics;
use crate::test_database::TestDatabaseBuilder;

/// Inspect uses on both sides of each branch. Read in reverse order as well
/// to ensure a cached result from one branch doesn't narrow its sibling.
fn check_branches(source: &str, expected: &[(&str, &str)]) {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("type");
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        source.into(),
    );
    let sema = Semantics::new(&db);
    let assignments: Vec<_> = sema
        .parse(file)
        .tree(&db)
        .syntax()
        .descendants()
        .filter_map(AssignStmt::cast)
        .collect();
    for &(name, want) in expected.iter().rev().chain(expected) {
        let value = assignments
            .iter()
            .find(|stmt| stmt.lhs().unwrap().syntax().text() == name)
            .unwrap()
            .rhs()
            .unwrap();
        let actual = sema.type_of_expr(file, &value).unwrap();
        assert_eq!(actual.display(&db).to_string(), want, "{name}");
    }
}

#[test]
fn reversed_operands_and_short_circuit_guards_keep_complementary_types() {
    check_branches(
        r#"def choose(x: int | string | None):
    if not (None == (x) or type(0) == type(x)):
        text = x
    else:
        rest = x
    if (x) != None and "string" != type((x)):
        number = x
    else:
        other = x
"#,
        &[
            ("text", "string"),
            ("rest", "None | int"),
            ("number", "int"),
            ("other", "None | string"),
        ],
    );
}

#[test]
fn membership_narrows_only_when_all_candidates_are_known() {
    check_branches(
        r#"def choose(x: int | string | None, candidate: string):
    if type(x) not in ("int", "string"):
        outside = x
    else:
        inside = x
    if type(x) in ["int", candidate]:
        partial = x
    else:
        complement = x
"#,
        &[
            ("outside", "None"),
            ("inside", "int | string"),
            ("partial", "None | int | string"),
            ("complement", "None | int | string"),
        ],
    );
}

#[test]
fn literal_inequality_removes_only_the_matching_alternative() {
    check_branches(
        "def choose(flag: bool):\n    if False != (flag):\n        yes = flag\n    else:\n        no = flag\n",
        &[("yes", "Literal[True]"), ("no", "Literal[False]")],
    );
}
