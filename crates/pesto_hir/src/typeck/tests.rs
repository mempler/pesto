use std::cmp::Ordering;
use std::fmt::Write;

use expect_test::Expect;
use expect_test::expect;
use itertools::Itertools;
use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::parse;
use pesto_syntax::ast::AstNode;
use pesto_test_util::FixtureType;

use crate::Db as _;
use crate::DisplayWithDb;
use crate::InferenceOptions;
use crate::source_map;
use crate::test_database::TestDatabaseBuilder;
use crate::typeck::Ty;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;

fn check_infer(input: &str, expect: Expect) {
    check_infer_with_options(
        input,
        expect,
        InferenceOptions {
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
}

fn check_infer_with_code_flow_analysis(input: &str, expect: Expect) {
    check_infer_with_options(
        input,
        expect,
        InferenceOptions {
            use_code_flow_analysis: true,
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
}

fn check_infer_with_unused_definitions(input: &str, expect: Expect) {
    check_infer_with_options(input, expect, Default::default());
}

fn check_infer_with_options(input: &str, expect: Expect, options: InferenceOptions) {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("provider");
    builder.add_function("rule");
    builder.add_function("macro");
    builder.add_function("subrule");
    builder.add_function("aspect");
    builder.add_function("module_extension");
    builder.add_function("select");
    builder.add_function("struct");
    builder.add_type(FixtureType::new("File", vec![], vec![]));
    builder.add_type(FixtureType::new("Target", vec![], vec![]));
    builder.add_type(FixtureType::new(
        "ctx",
        vec![
            ("attr", "struct"),
            ("executable", "struct"),
            ("file", "struct"),
            ("files", "struct"),
            ("outputs", "struct"),
        ],
        vec![],
    ));
    builder.add_type(FixtureType::new(
        "subrule_ctx",
        vec![("attr", "struct")],
        vec![],
    ));
    builder.add_type(FixtureType::new("module_ctx", vec![], vec![]));
    builder.add_type(FixtureType::new(
        "repository_ctx",
        vec![("attr", "struct")],
        vec![],
    ));
    builder.add_type(FixtureType::new(
        "DefaultInfo",
        vec![("file", "string")],
        vec![],
    ));
    builder.add_type(FixtureType::new(
        "FeatureFlagInfo",
        vec![("value", "string")],
        vec![],
    ));
    builder.add_type(FixtureType::new(
        "config_common",
        vec![],
        vec!["FeatureFlagInfo"],
    ));
    builder.add_function("DefaultInfo");
    builder.add_type(FixtureType::new(
        "PyInfo",
        vec![("field1", "string")],
        vec![],
    ));
    builder.add_type(FixtureType::new("CcInfo", vec![], vec![]));
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec![
            "bool",
            "dormant_label",
            "dormant_label_list",
            "int",
            "int_list",
            "label",
            "label_keyed_string_dict",
            "label_list",
            "label_list_dict",
            "output",
            "output_list",
            "string",
            "string_dict",
            "string_keyed_label_dict",
            "string_list",
            "string_list_dict",
        ],
    ));
    builder.add_global("attr", "attr");
    builder.add_global("config_common", "config_common");
    builder.add_global("PyInfo", "PyInfo");
    builder.set_inference_options(options);

    let mut db = builder.build();
    let file_id = FileId(0);
    let file = db.create_file(
        file_id,
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        input.to_string(),
    );
    let root = parse(&db, file).syntax(&db);
    let source_map = source_map(&db, file);
    let mut res = String::new();

    for (ptr, range) in source_map
        .expr_map
        .keys()
        .map(|ptr| (ptr, ptr.syntax_node_ptr().text_range()))
        .sorted_by(|(_, lhs), (_, rhs)| {
            if lhs.contains_range(*rhs) {
                Ordering::Greater
            } else if rhs.contains_range(*lhs) {
                Ordering::Less
            } else {
                lhs.start().cmp(&rhs.start())
            }
        })
    {
        let expr = *source_map.expr_map.get(ptr).unwrap();
        let ty = db.gcx().with_tcx(&db, |tcx| tcx.infer_expr(file, expr));
        let node = ptr.to_node(&root);
        writeln!(
            res,
            "{:?}..{:?} {:?}: {}",
            range.start(),
            range.end(),
            node.syntax().text(),
            ty.display(&db)
        )
        .unwrap();
    }

    for (ptr, _) in source_map
        .param_map
        .keys()
        .map(|ptr| (ptr, ptr.syntax_node_ptr().text_range()))
        .sorted_by(|(_, lhs), (_, rhs)| {
            if lhs.contains_range(*rhs) {
                Ordering::Greater
            } else if rhs.contains_range(*lhs) {
                Ordering::Less
            } else {
                lhs.start().cmp(&rhs.start())
            }
        })
    {
        let param = *source_map.param_map.get(ptr).unwrap();
        db.gcx().with_tcx(&db, |tcx| {
            tcx.infer_param(file, param);
        });
    }

    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    if !diagnostics.is_empty() {
        res.push('\n');
        for diagnostic in diagnostics
            .into_iter()
            .sorted_by(|lhs, rhs| lhs.range.range.start().cmp(&rhs.range.range.start()))
        {
            writeln!(
                res,
                "{:?}..{:?} {}",
                diagnostic.range.range.start(),
                diagnostic.range.range.end(),
                diagnostic.message
            )
            .unwrap();
        }
    }

    expect.assert_eq(&res);
}

#[test]
fn test_infer_basic_exprs() {
    check_infer(
        r#"None
True
False
0
0.
"hello"
b"hello"
["foo", "bar"]
(1, 2, 3)
{"a": 1}
"#,
        expect![[r#"
            0..4 "None": None
            5..9 "True": Literal[True]
            10..15 "False": Literal[False]
            16..17 "0": Literal[0]
            18..20 "0.": float
            21..28 "\"hello\"": Literal["hello"]
            29..37 "b\"hello\"": bytes
            39..44 "\"foo\"": Literal["foo"]
            46..51 "\"bar\"": Literal["bar"]
            38..52 "[\"foo\", \"bar\"]": list[string]
            54..55 "1": Literal[1]
            57..58 "2": Literal[2]
            60..61 "3": Literal[3]
            53..62 "(1, 2, 3)": tuple[Literal[1], Literal[2], Literal[3]]
            64..67 "\"a\"": Literal["a"]
            69..70 "1": Literal[1]
            63..71 "{\"a\": 1}": dict[string, int]
        "#]],
    );
}

#[test]
fn test_infer_assign_stmt() {
    check_infer(
        r#"
a = 1
b, c = 2, 3
(d) = True
([e, f], g) = ((1, "a"), 3)
h, i = [4, 5, 6]
"#,
        expect![[r#"
            1..2 "a": Literal[1]
            5..6 "1": Literal[1]
            7..8 "b": Literal[2]
            10..11 "c": Literal[3]
            7..11 "b, c": tuple[Literal[2], Literal[3]]
            14..15 "2": Literal[2]
            17..18 "3": Literal[3]
            14..18 "2, 3": tuple[Literal[2], Literal[3]]
            20..21 "d": Literal[True]
            19..22 "(d)": Literal[True]
            25..29 "True": Literal[True]
            32..33 "e": Literal[1]
            35..36 "f": Literal["a"]
            31..37 "[e, f]": list[Unknown]
            39..40 "g": Literal[3]
            30..41 "([e, f], g)": tuple[list[Unknown], Literal[3]]
            46..47 "1": Literal[1]
            49..52 "\"a\"": Literal["a"]
            45..53 "(1, \"a\")": tuple[Literal[1], Literal["a"]]
            55..56 "3": Literal[3]
            44..57 "((1, \"a\"), 3)": tuple[tuple[Literal[1], Literal["a"]], Literal[3]]
            58..59 "h": int
            61..62 "i": int
            58..62 "h, i": tuple[int, int]
            66..67 "4": Literal[4]
            69..70 "5": Literal[5]
            72..73 "6": Literal[6]
            65..74 "[4, 5, 6]": list[int]
        "#]],
    );
}

#[test]
fn test_common_type() {
    check_infer(
        r#"
[]
[1, 2]
[1, "a"]
{}
{"a": 1}
{"a": 1, "b": "c"}
{"a": 1, 1: "a"}
"#,
        expect![[r#"
            1..3 "[]": list[Unknown]
            5..6 "1": Literal[1]
            8..9 "2": Literal[2]
            4..10 "[1, 2]": list[int]
            12..13 "1": Literal[1]
            15..18 "\"a\"": Literal["a"]
            11..19 "[1, \"a\"]": list[Unknown]
            20..22 "{}": dict[Unknown, Unknown]
            24..27 "\"a\"": Literal["a"]
            29..30 "1": Literal[1]
            23..31 "{\"a\": 1}": dict[string, int]
            33..36 "\"a\"": Literal["a"]
            38..39 "1": Literal[1]
            41..44 "\"b\"": Literal["b"]
            46..49 "\"c\"": Literal["c"]
            32..50 "{\"a\": 1, \"b\": \"c\"}": dict[string, Unknown]
            52..55 "\"a\"": Literal["a"]
            57..58 "1": Literal[1]
            60..61 "1": Literal[1]
            63..66 "\"a\"": Literal["a"]
            51..67 "{\"a\": 1, 1: \"a\"}": dict[string | int, Unknown]
        "#]],
    );
}

#[test]
fn test_bad_assign_type_comment() {
    check_infer(
        r#"
greeting = 1 # type: string
    "#,
        expect![[r#"
            1..9 "greeting": string
            12..13 "1": Literal[1]

            12..13 Expression of type "Literal[1]" cannot be assigned to variable of type "string"
        "#]],
    );
}

#[test]
fn test_type_ignore_comment() {
    check_infer(
        r#"
res1 = 1 + "x"
res2 = 2 + "y" # type: ignore
    "#,
        expect![[r#"
            1..5 "res1": Unknown
            8..9 "1": Literal[1]
            12..15 "\"x\"": Literal["x"]
            8..15 "1 + \"x\"": Unknown
            16..20 "res2": Unknown
            23..24 "2": Literal[2]
            27..30 "\"y\"": Literal["y"]
            23..30 "2 + \"y\"": Unknown

            8..15 Operator "+" not supported for types "Literal[1]" and "Literal["x"]"
        "#]],
    );
}

#[test]
fn test_invalid_type_refs() {
    check_infer(
        r#"
num = 1 # type: foo

def frobnicate(
    x, # type: bar
):
    pass
"#,
        expect![[r#"
            1..4 "num": Literal[1]
            7..8 "1": Literal[1]

            9..20 Unknown type "foo"
            42..43 Unknown type "bar"
        "#]],
    );
}

#[test]
fn test_union() {
    check_infer(
        r#"
def foo(x):
    # type: (int) -> None
    pass

def bar(x):
    # type: (int | string | None) -> None
    pass

x = 1 # type: int | None
foo(x)
bar(x)
bar(2)

y = "hello" # type: int | string
bar(y)

y = "goodbye" # type: int | string | float | None
bar(y)
"#,
        expect![[r#"
            113..114 "x": int | None
            117..118 "1": Literal[1]
            138..141 "foo": def foo(x: int) -> None
            142..143 "x": int | None
            138..144 "foo(x)": None
            145..148 "bar": def bar(x: int | string | None) -> None
            149..150 "x": int | None
            145..151 "bar(x)": None
            152..155 "bar": def bar(x: int | string | None) -> None
            156..157 "2": Literal[2]
            152..158 "bar(2)": None
            160..161 "y": int | string
            164..171 "\"hello\"": Literal["hello"]
            193..196 "bar": def bar(x: int | string | None) -> None
            197..198 "y": int | string
            193..199 "bar(y)": None
            201..202 "y": int | string | float | None
            205..214 "\"goodbye\"": Literal["goodbye"]
            251..254 "bar": def bar(x: int | string | None) -> None
            255..256 "y": int | string | float | None
            251..257 "bar(y)": None

            255..256 Argument of type "int | string | float | None" cannot be assigned to parameter of type "int | string | None"
        "#]],
    );
}

#[test]
fn test_call_full() {
    check_infer(
        r#"
def foo(a, b, *args, d, **kwargs):
    pass

foo(1, 2, 3, 4, d=5, e=6)
"#,
        expect![[r#"
            46..49 "foo": def foo(a: int, b: int, *args, d: int, **kwargs: int) -> None
            50..51 "1": Literal[1]
            53..54 "2": Literal[2]
            56..57 "3": Literal[3]
            59..60 "4": Literal[4]
            64..65 "5": Literal[5]
            69..70 "6": Literal[6]
            46..71 "foo(1, 2, 3, 4, d=5, e=6)": None
        "#]],
    );
}

#[test]
fn test_call_varargs_kwargs() {
    check_infer(
        r#"
def foo(*args, **kwargs):
    pass

foo(1, 2, a=3, b=4)
"#,
        expect![[r#"
            37..40 "foo": def foo(*args, **kwargs: int) -> None
            41..42 "1": Literal[1]
            44..45 "2": Literal[2]
            49..50 "3": Literal[3]
            54..55 "4": Literal[4]
            37..56 "foo(1, 2, a=3, b=4)": None
        "#]],
    );
}

#[test]
fn test_call_unexpected_argument() {
    check_infer(
        r#"
def foo(bar):
    pass

foo(1)
foo(baz=1)
    "#,
        expect![[r#"
            25..28 "foo": def foo(bar: int) -> None
            29..30 "1": Literal[1]
            25..31 "foo(1)": None
            32..35 "foo": def foo(bar: int) -> None
            40..41 "1": Literal[1]
            32..42 "foo(baz=1)": None

            32..42 Argument missing for parameter(s) "bar"
            40..41 Unexpected keyword argument "baz"
        "#]],
    );
}

#[test]
fn test_call_keyword_only() {
    check_infer(
        r#"
def foo(*, bar):
    pass

foo(1)
foo(2, bar=3)
foo(bar=4)
"#,
        expect![[r#"
            28..31 "foo": def foo(*, bar: int) -> None
            32..33 "1": Literal[1]
            28..34 "foo(1)": None
            35..38 "foo": def foo(*, bar: int) -> None
            39..40 "2": Literal[2]
            46..47 "3": Literal[3]
            35..48 "foo(2, bar=3)": None
            49..52 "foo": def foo(*, bar: int) -> None
            57..58 "4": Literal[4]
            49..59 "foo(bar=4)": None

            28..34 Argument missing for parameter(s) "bar"
            32..33 Unexpected positional argument
            39..40 Unexpected positional argument
        "#]],
    );
}

#[test]
fn test_call_redundant_kwargs() {
    check_infer(
        r#"
def foo(bar):
    pass

foo(bar=1, bar=2)
"#,
        expect![[r#"
            25..28 "foo": def foo(bar: int) -> None
            33..34 "1": Literal[1]
            40..41 "2": Literal[2]
            25..42 "foo(bar=1, bar=2)": None

            40..41 Unexpected keyword argument "bar"
        "#]],
    );
}

#[test]
fn test_call_expr_arg_order() {
    check_infer(
        r#"
def foo(x, y):
    pass

args = []
kwargs = {}
foo(y=1, 2)
foo(**kwargs, 2)
foo(y=1, *args)
foo(**kwargs, *args)
"#,
        expect![[r#"
            26..30 "args": list[Unknown]
            33..35 "[]": list[Unknown]
            36..42 "kwargs": dict[Unknown, Unknown]
            45..47 "{}": dict[Unknown, Unknown]
            48..51 "foo": def foo(x, y: int) -> None
            54..55 "1": Literal[1]
            57..58 "2": Literal[2]
            48..59 "foo(y=1, 2)": None
            60..63 "foo": def foo(x, y: int) -> None
            66..72 "kwargs": dict[Unknown, Unknown]
            74..75 "2": Literal[2]
            60..76 "foo(**kwargs, 2)": None
            77..80 "foo": def foo(x, y: int) -> None
            83..84 "1": Literal[1]
            87..91 "args": list[Unknown]
            77..92 "foo(y=1, *args)": None
            93..96 "foo": def foo(x, y: int) -> None
            99..105 "kwargs": dict[Unknown, Unknown]
            108..112 "args": list[Unknown]
            93..113 "foo(**kwargs, *args)": None

            57..58 Positional argument cannot follow keyword arguments
            74..75 Positional argument cannot follow keyword argument unpacking
            83..84 Unexpected keyword argument "y"
            87..91 Unpacked iterable argument cannot follow keyword arguments
            108..112 Unpacked iterable argument cannot follow keyword argument unpacking
        "#]],
    );
}

#[test]
fn test_dict_constructor() {
    check_infer(
        r#"
foo = dict(a = 1, b = 2, c = 3)
bar = dict(d = 4, e = "five", f = 6.)
baz = dict()
"#,
        expect![[r#"
            1..4 "foo": dict[string, int]
            7..11 "dict": def dict(x0: dict[Unknown, Unknown] | Iterable[Iterable[Any]] = None, **kwargs) -> dict[Unknown, Unknown]
            16..17 "1": Literal[1]
            23..24 "2": Literal[2]
            30..31 "3": Literal[3]
            7..32 "dict(a = 1, b = 2, c = 3)": dict[string, int]
            33..36 "bar": dict[string, Unknown]
            39..43 "dict": def dict(x0: dict[Unknown, Unknown] | Iterable[Iterable[Any]] = None, **kwargs) -> dict[Unknown, Unknown]
            48..49 "4": Literal[4]
            55..61 "\"five\"": Literal["five"]
            67..69 "6.": float
            39..70 "dict(d = 4, e = \"five\", f = 6.)": dict[string, Unknown]
            71..74 "baz": dict[Unknown, Unknown]
            77..81 "dict": def dict(x0: dict[Unknown, Unknown] | Iterable[Iterable[Any]] = None, **kwargs) -> dict[Unknown, Unknown]
            77..83 "dict()": dict[Unknown, Unknown]
        "#]],
    );
}

#[test]
fn test_dict_union() {
    check_infer(
        r#"
a = 1 # type: int | string | int
x = {"x": 1}
y = {1: "x"}
z = x | y
"#,
        expect![[r#"
            1..2 "a": int | string
            5..6 "1": Literal[1]
            34..35 "x": dict[string, int]
            39..42 "\"x\"": Literal["x"]
            44..45 "1": Literal[1]
            38..46 "{\"x\": 1}": dict[string, int]
            47..48 "y": dict[int, string]
            52..53 "1": Literal[1]
            55..58 "\"x\"": Literal["x"]
            51..59 "{1: \"x\"}": dict[int, string]
            60..61 "z": dict[string | int, int | string]
            64..65 "x": dict[string, int]
            68..69 "y": dict[int, string]
            64..69 "x | y": dict[string | int, int | string]
        "#]],
    );
}

#[test]
fn test_list_addition() {
    check_infer(
        r#"
a = [1] + [2]
x = [1, 2, 3] + ["a", "b", "c"]    
y = x[0]
i = 1 # type: int | string
j = [i] + [""]
"#,
        expect![[r#"
            1..2 "a": list[int]
            6..7 "1": Literal[1]
            5..8 "[1]": list[int]
            12..13 "2": Literal[2]
            11..14 "[2]": list[int]
            5..14 "[1] + [2]": list[int]
            15..16 "x": list[int | string]
            20..21 "1": Literal[1]
            23..24 "2": Literal[2]
            26..27 "3": Literal[3]
            19..28 "[1, 2, 3]": list[int]
            32..35 "\"a\"": Literal["a"]
            37..40 "\"b\"": Literal["b"]
            42..45 "\"c\"": Literal["c"]
            31..46 "[\"a\", \"b\", \"c\"]": list[string]
            19..46 "[1, 2, 3] + [\"a\", \"b\", \"c\"]": list[int | string]
            51..52 "y": int | string
            55..56 "x": list[int | string]
            57..58 "0": Literal[0]
            55..59 "x[0]": int | string
            60..61 "i": int | string
            64..65 "1": Literal[1]
            87..88 "j": list[int | string]
            92..93 "i": int | string
            91..94 "[i]": list[int | string]
            98..100 "\"\"": Literal[""]
            97..101 "[\"\"]": list[string]
            91..101 "[i] + [\"\"]": list[int | string]
        "#]],
    );
}

#[test]
fn test_sequence_repetition() {
    check_infer(
        r#"
"abc" * 3
3 * "abc"
b"abc" * 3
3 * b"abc"
[1] * 3
3 * [1]
x = (1, "") # type: tuple[int, string]
x * 3
3 * x
y = (1, "") # type: tuple[int | string, ...]
y * 3
3 * y
"#,
        expect![[r#"
            1..6 "\"abc\"": Literal["abc"]
            9..10 "3": Literal[3]
            1..10 "\"abc\" * 3": string
            11..12 "3": Literal[3]
            15..20 "\"abc\"": Literal["abc"]
            11..20 "3 * \"abc\"": string
            21..27 "b\"abc\"": bytes
            30..31 "3": Literal[3]
            21..31 "b\"abc\" * 3": bytes
            32..33 "3": Literal[3]
            36..42 "b\"abc\"": bytes
            32..42 "3 * b\"abc\"": bytes
            44..45 "1": Literal[1]
            43..46 "[1]": list[int]
            49..50 "3": Literal[3]
            43..50 "[1] * 3": list[int]
            51..52 "3": Literal[3]
            56..57 "1": Literal[1]
            55..58 "[1]": list[int]
            51..58 "3 * [1]": list[int]
            59..60 "x": tuple[int, string]
            64..65 "1": Literal[1]
            67..69 "\"\"": Literal[""]
            63..70 "(1, \"\")": tuple[Literal[1], Literal[""]]
            98..99 "x": tuple[int, string]
            102..103 "3": Literal[3]
            98..103 "x * 3": tuple[int | string, ...]
            104..105 "3": Literal[3]
            108..109 "x": tuple[int, string]
            104..109 "3 * x": tuple[int | string, ...]
            110..111 "y": tuple[int | string, ...]
            115..116 "1": Literal[1]
            118..120 "\"\"": Literal[""]
            114..121 "(1, \"\")": tuple[Literal[1], Literal[""]]
            155..156 "y": tuple[int | string, ...]
            159..160 "3": Literal[3]
            155..160 "y * 3": tuple[int | string, ...]
            161..162 "3": Literal[3]
            165..166 "y": tuple[int | string, ...]
            161..166 "3 * y": tuple[int | string, ...]
        "#]],
    );
}

#[test]
fn test_struct() {
    check_infer(
        r#"
foo = struct(a = 1, b = "bar")
foo.a
foo.b
foo.c
"#,
        expect![[r#"
            1..4 "foo": struct
            7..13 "struct": def struct(*args, **kwargs) -> Unknown
            18..19 "1": Literal[1]
            25..30 "\"bar\"": Literal["bar"]
            7..31 "struct(a = 1, b = \"bar\")": struct
            32..35 "foo": struct
            32..37 "foo.a": Literal[1]
            38..41 "foo": struct
            38..43 "foo.b": Literal["bar"]
            44..47 "foo": struct
            44..49 "foo.c": Unknown
        "#]],
    );
}

#[test]
fn test_provider() {
    check_infer(
        r#"
DataInfo = provider(
    fields = {
        "foo": "The foo field",
        "bar": "The bar field",
    },
)

info = DataInfo(foo = "foo", bar = "bar")
    "#,
        expect![[r#"
            1..9 "DataInfo": Provider[DataInfo]
            12..20 "provider": def provider(*args, **kwargs) -> Unknown
            45..50 "\"foo\"": Literal["foo"]
            52..67 "\"The foo field\"": Literal["The foo field"]
            77..82 "\"bar\"": Literal["bar"]
            84..99 "\"The bar field\"": Literal["The bar field"]
            35..106 "{\n        \"foo\": \"The foo field\",\n        \"bar\": \"The bar field\",\n    }": dict[string, string]
            12..109 "provider(\n    fields = {\n        \"foo\": \"The foo field\",\n        \"bar\": \"The bar field\",\n    },\n)": Provider[DataInfo]
            111..115 "info": DataInfo
            118..126 "DataInfo": Provider[DataInfo]
            133..138 "\"foo\"": Literal["foo"]
            146..151 "\"bar\"": Literal["bar"]
            118..152 "DataInfo(foo = \"foo\", bar = \"bar\")": DataInfo
        "#]],
    );
}

#[test]
fn test_provider_constructor() {
    check_infer(
        r#"
def validate(*args, **kwargs):
    pass

DataInfo, data_info_ctor = provider(init = validate)
info1 = DataInfo()
info2 = DataInfo()
    "#,
        expect![[r#"
            42..50 "DataInfo": Provider[DataInfo]
            52..66 "data_info_ctor": ProviderRawConstructor
            42..66 "DataInfo, data_info_ctor": tuple[Provider[DataInfo], ProviderRawConstructor]
            69..77 "provider": def provider(*args, **kwargs) -> Unknown
            85..93 "validate": def validate(*args, **kwargs) -> None
            69..94 "provider(init = validate)": tuple[Provider[DataInfo], ProviderRawConstructor]
            95..100 "info1": DataInfo
            103..111 "DataInfo": Provider[DataInfo]
            103..113 "DataInfo()": DataInfo
            114..119 "info2": DataInfo
            122..130 "DataInfo": Provider[DataInfo]
            122..132 "DataInfo()": DataInfo
        "#]],
    );
}

#[test]
fn test_anonymous_provider() {
    check_infer(
        r#"
providers = struct(DefaultInfo = provider())
info = providers.DefaultInfo()

providers = struct(result = provider(init = None))
info1 = providers.result[0]()
info2 = providers.result[1]()
"#,
        expect![[r#"
            1..10 "providers": struct
            13..19 "struct": def struct(*args, **kwargs) -> Unknown
            34..42 "provider": def provider(*args, **kwargs) -> Unknown
            34..44 "provider()": Provider[_]
            13..45 "struct(DefaultInfo = provider())": struct
            46..50 "info": _
            53..62 "providers": struct
            53..74 "providers.DefaultInfo": Provider[_]
            53..76 "providers.DefaultInfo()": _
            78..87 "providers": struct
            90..96 "struct": def struct(*args, **kwargs) -> Unknown
            106..114 "provider": def provider(*args, **kwargs) -> Unknown
            122..126 "None": None
            106..127 "provider(init = None)": tuple[Provider[_], ProviderRawConstructor]
            90..128 "struct(result = provider(init = None))": struct
            129..134 "info1": _
            137..146 "providers": struct
            137..153 "providers.result": tuple[Provider[_], ProviderRawConstructor]
            154..155 "0": Literal[0]
            137..156 "providers.result[0]": Provider[_]
            137..158 "providers.result[0]()": _
            159..164 "info2": _
            167..176 "providers": struct
            167..183 "providers.result": tuple[Provider[_], ProviderRawConstructor]
            184..185 "1": Literal[1]
            167..186 "providers.result[1]": ProviderRawConstructor
            167..188 "providers.result[1]()": _
        "#]],
    );
}

#[test]
fn test_provider_indexing() {
    check_infer(
        r#"
GoInfo = provider()

def foo(foo, bar, baz):
    # type: (Unknown, Any) -> None
    info1 = foo[GoInfo]
    info2 = bar[GoInfo]
    x1 = foo[0]
    x2 = bar[0]
"#,
        expect![[r#"
            1..7 "GoInfo": Provider[GoInfo]
            10..18 "provider": def provider(*args, **kwargs) -> Unknown
            10..20 "provider()": Provider[GoInfo]
            85..90 "info1": GoInfo
            93..96 "foo": Unknown
            97..103 "GoInfo": Provider[GoInfo]
            93..104 "foo[GoInfo]": GoInfo
            109..114 "info2": GoInfo
            117..120 "bar": Any
            121..127 "GoInfo": Provider[GoInfo]
            117..128 "bar[GoInfo]": GoInfo
            133..135 "x1": Unknown
            138..141 "foo": Unknown
            142..143 "0": Literal[0]
            138..144 "foo[0]": Unknown
            149..151 "x2": Unknown
            154..157 "bar": Any
            158..159 "0": Literal[0]
            154..160 "bar[0]": Unknown
        "#]],
    );
}

#[test]
fn test_provider_type_comments() {
    check_infer(
        r#"
DataInfo = provider(
    fields = {
        "foo": "The foo field",
    },
)

def a():
    return DataInfo(foo = "abc")

def f(info):
    # type: (DataInfo) -> list[DataInfo]
    print(info.foo)
    return [info]

info1 = a() # type: DataInfo
info2 = a() # type: DataInfo | None
infos = f(info1)
"#,
        expect![[r#"
            1..9 "DataInfo": Provider[DataInfo]
            12..20 "provider": def provider(*args, **kwargs) -> Unknown
            45..50 "\"foo\"": Literal["foo"]
            52..67 "\"The foo field\"": Literal["The foo field"]
            35..74 "{\n        \"foo\": \"The foo field\",\n    }": dict[string, string]
            12..77 "provider(\n    fields = {\n        \"foo\": \"The foo field\",\n    },\n)": Provider[DataInfo]
            99..107 "DataInfo": Provider[DataInfo]
            114..119 "\"abc\"": Literal["abc"]
            99..120 "DataInfo(foo = \"abc\")": DataInfo
            180..185 "print": def print(*args: Any, sep: string = None) -> None
            186..190 "info": DataInfo
            186..194 "info.foo": Unknown
            180..195 "print(info.foo)": None
            208..212 "info": DataInfo
            207..213 "[info]": list[DataInfo]
            215..220 "info1": DataInfo
            223..224 "a": def a() -> DataInfo
            223..226 "a()": DataInfo
            244..249 "info2": DataInfo | None
            252..253 "a": def a() -> DataInfo
            252..255 "a()": DataInfo
            280..285 "infos": list[DataInfo]
            288..289 "f": def f(info: DataInfo) -> list[DataInfo]
            290..295 "info1": DataInfo
            288..296 "f(info1)": list[DataInfo]
        "#]],
    );
}

#[test]
fn test_path_type_comments() {
    check_infer(
        r#"
DataInfo = provider()
api = struct(DataInfo = DataInfo)

def foo(info):
    # type: (api.DataInfo) -> api.DataInfo
    return info

res = foo(api.DataInfo())
"#,
        expect![[r#"
            1..9 "DataInfo": Provider[DataInfo]
            12..20 "provider": def provider(*args, **kwargs) -> Unknown
            12..22 "provider()": Provider[DataInfo]
            23..26 "api": struct
            29..35 "struct": def struct(*args, **kwargs) -> Unknown
            47..55 "DataInfo": Provider[DataInfo]
            29..56 "struct(DataInfo = DataInfo)": struct
            127..131 "info": DataInfo
            133..136 "res": DataInfo
            139..142 "foo": def foo(info: DataInfo) -> DataInfo
            143..146 "api": struct
            143..155 "api.DataInfo": Provider[DataInfo]
            143..157 "api.DataInfo()": DataInfo
            139..158 "foo(api.DataInfo())": DataInfo
        "#]],
    );
}

#[test]
fn test_unary_expr() {
    check_infer(
        r#"
a = +1
b = -1
c = ~1
d = +1.
e = -1.
f = ~1.
g = not 3
h = 1 # type: Unknown
i = not h
j = 1 # type: Any
k = not j
l = ~"abc"
m = 1 # type: int | float
n = +m
o = ~m
"#,
        expect![[r#"
            1..2 "a": int
            6..7 "1": Literal[1]
            5..7 "+1": int
            8..9 "b": int
            13..14 "1": Literal[1]
            12..14 "-1": int
            15..16 "c": int
            20..21 "1": Literal[1]
            19..21 "~1": int
            22..23 "d": float
            27..29 "1.": float
            26..29 "+1.": float
            30..31 "e": float
            35..37 "1.": float
            34..37 "-1.": float
            38..39 "f": Unknown
            43..45 "1.": float
            42..45 "~1.": Unknown
            46..47 "g": bool
            54..55 "3": Literal[3]
            50..55 "not 3": bool
            56..57 "h": Unknown
            60..61 "1": Literal[1]
            78..79 "i": bool
            86..87 "h": Unknown
            82..87 "not h": bool
            88..89 "j": Any
            92..93 "1": Literal[1]
            106..107 "k": bool
            114..115 "j": Any
            110..115 "not j": bool
            116..117 "l": Unknown
            121..126 "\"abc\"": Literal["abc"]
            120..126 "~\"abc\"": Unknown
            127..128 "m": int | float
            131..132 "1": Literal[1]
            153..154 "n": int | float
            158..159 "m": int | float
            157..159 "+m": int | float
            160..161 "o": Unknown
            165..166 "m": int | float
            164..166 "~m": Unknown

            42..45 Operator "~" is not supported for type "float"
            120..126 Operator "~" is not supported for type "Literal["abc"]"
            164..166 Operator "~" is not supported for type "int | float"
        "#]],
    );
}

#[test]
fn test_if_expr() {
    check_infer(
        r#"
x = 3 if True else 4
y = 1. if True else ""
"#,
        expect![[r#"
            1..2 "x": int
            5..6 "3": Literal[3]
            10..14 "True": Literal[True]
            20..21 "4": Literal[4]
            5..21 "3 if True else 4": int
            22..23 "y": float | string
            26..28 "1.": float
            32..36 "True": Literal[True]
            42..44 "\"\"": Literal[""]
            26..44 "1. if True else \"\"": float | string
        "#]],
    );
}

#[test]
fn test_sequence_assignments() {
    check_infer(
        r#"
def foo(foo, bar):
    # type: (list[Unknown], Iterable[Unknown]) -> Unknown
    pass

a = [] # type: Sequence[Unknown]
foo(a, a)
foo([], [])
"#,
        expect![[r#"
            88..89 "a": Sequence[Unknown]
            92..94 "[]": list[Unknown]
            121..124 "foo": def foo(foo: list[Unknown], bar: Iterable[Unknown]) -> Unknown
            125..126 "a": Sequence[Unknown]
            128..129 "a": Sequence[Unknown]
            121..130 "foo(a, a)": Unknown
            131..134 "foo": def foo(foo: list[Unknown], bar: Iterable[Unknown]) -> Unknown
            135..137 "[]": list[Unknown]
            139..141 "[]": list[Unknown]
            131..142 "foo([], [])": Unknown
        "#]],
    );
}

#[test]
fn test_tuple_assignments() {
    check_infer(
        r#"
"abc".startswith("a")
"abc".startswith(("abc", "ABC"))
"abc".startswith(("abc", 1))
"#,
        expect![[r#"
            1..6 "\"abc\"": Literal["abc"]
            1..17 "\"abc\".startswith": def startswith(x0: string | tuple[string, ...], x1: int = None, x2: int = None) -> bool
            18..21 "\"a\"": Literal["a"]
            1..22 "\"abc\".startswith(\"a\")": bool
            23..28 "\"abc\"": Literal["abc"]
            23..39 "\"abc\".startswith": def startswith(x0: string | tuple[string, ...], x1: int = None, x2: int = None) -> bool
            41..46 "\"abc\"": Literal["abc"]
            48..53 "\"ABC\"": Literal["ABC"]
            40..54 "(\"abc\", \"ABC\")": tuple[Literal["abc"], Literal["ABC"]]
            23..55 "\"abc\".startswith((\"abc\", \"ABC\"))": bool
            56..61 "\"abc\"": Literal["abc"]
            56..72 "\"abc\".startswith": def startswith(x0: string | tuple[string, ...], x1: int = None, x2: int = None) -> bool
            74..79 "\"abc\"": Literal["abc"]
            81..82 "1": Literal[1]
            73..83 "(\"abc\", 1)": tuple[Literal["abc"], Literal[1]]
            56..84 "\"abc\".startswith((\"abc\", 1))": bool

            73..83 Argument of type "tuple[Literal["abc"], Literal[1]]" cannot be assigned to parameter of type "string | tuple[string, ...]"
        "#]],
    );
}

#[test]
fn test_slice_expr() {
    check_infer(
        r#"
x = [1, 2, 3]
x[:]
x[1:]
x[:1]
x[::2]
x[0:2:2]
x["a":None:x]

a = "abc"[:]
b = b"abc"[:]
c = ("a", 1, [])[:]
d = range(10)[:]
e = [1, 2, 3] # type: Sequence[int]
f = e[:]
g = {}[:]

def foo(*nums):
    # type: (*int) -> None
    nums[:]
"#,
        expect![[r#"
            1..2 "x": list[int]
            6..7 "1": Literal[1]
            9..10 "2": Literal[2]
            12..13 "3": Literal[3]
            5..14 "[1, 2, 3]": list[int]
            15..16 "x": list[int]
            15..19 "x[:]": list[int]
            20..21 "x": list[int]
            22..23 "1": Literal[1]
            20..25 "x[1:]": list[int]
            26..27 "x": list[int]
            29..30 "1": Literal[1]
            26..31 "x[:1]": list[int]
            32..33 "x": list[int]
            36..37 "2": Literal[2]
            32..38 "x[::2]": list[int]
            39..40 "x": list[int]
            41..42 "0": Literal[0]
            43..44 "2": Literal[2]
            45..46 "2": Literal[2]
            39..47 "x[0:2:2]": list[int]
            48..49 "x": list[int]
            50..53 "\"a\"": Literal["a"]
            54..58 "None": None
            59..60 "x": list[int]
            48..61 "x[\"a\":None:x]": list[int]
            63..64 "a": string
            67..72 "\"abc\"": Literal["abc"]
            67..75 "\"abc\"[:]": string
            76..77 "b": bytes
            80..86 "b\"abc\"": bytes
            80..89 "b\"abc\"[:]": bytes
            90..91 "c": string | int | list[Unknown]
            95..98 "\"a\"": Literal["a"]
            100..101 "1": Literal[1]
            103..105 "[]": list[Unknown]
            94..106 "(\"a\", 1, [])": tuple[Literal["a"], Literal[1], list[Unknown]]
            94..109 "(\"a\", 1, [])[:]": string | int | list[Unknown]
            110..111 "d": list[int]
            114..119 "range": def range(x0: int, x1: int = None, x2: int = None) -> range
            120..122 "10": Literal[10]
            114..123 "range(10)": range
            114..126 "range(10)[:]": list[int]
            127..128 "e": Sequence[int]
            132..133 "1": Literal[1]
            135..136 "2": Literal[2]
            138..139 "3": Literal[3]
            131..140 "[1, 2, 3]": list[int]
            163..164 "f": list[int]
            167..168 "e": Sequence[int]
            167..171 "e[:]": list[int]
            172..173 "g": Unknown
            176..178 "{}": dict[Unknown, Unknown]
            176..181 "{}[:]": Unknown
            230..234 "nums": tuple[int, ...]
            230..237 "nums[:]": list[int]

            50..53 `start`, `stop`, and `step` operands must be integers or `None`
            59..60 `start`, `stop`, and `step` operands must be integers or `None`
            176..181 Cannot slice expression of type "dict[Unknown, Unknown]"
        "#]],
    );
}

#[test]
fn test_paren_expr() {
    check_infer(
        r#"
()
(1)
(1,)
(1, 2)
"#,
        expect![[r#"
            1..3 "()": tuple[]
            5..6 "1": Literal[1]
            4..7 "(1)": Literal[1]
            9..10 "1": Literal[1]
            8..12 "(1,)": tuple[Literal[1]]
            14..15 "1": Literal[1]
            17..18 "2": Literal[2]
            13..19 "(1, 2)": tuple[Literal[1], Literal[2]]
        "#]],
    );
}

#[test]
fn test_field_signature_struct() {
    check_infer(
        r#"
def _impl(ctx):
    # type: (ctx) -> Unknown
    ctx.executable.foo
    ctx.file.bar
    ctx.files.baz
    ctx.outputs.qux
"#,
        expect![[r#"
            50..53 "ctx": ctx
            50..64 "ctx.executable": struct
            50..68 "ctx.executable.foo": File
            73..76 "ctx": ctx
            73..81 "ctx.file": struct
            73..85 "ctx.file.bar": File
            90..93 "ctx": ctx
            90..99 "ctx.files": struct
            90..103 "ctx.files.baz": list[File]
            108..111 "ctx": ctx
            108..119 "ctx.outputs": struct
            108..123 "ctx.outputs.qux": File
            "#]],
    );
}

#[test]
fn test_macro() {
    check_infer(
        r#"
def _impl():
    pass

miniature = macro(
    implementation = _impl,
    attrs = {
        "a": attr.string(),
        "b": attr.string(),
        "c": attr.string(mandatory=True),
        "d": None,
    }
)

miniature(
    a = "abc",
    b = 1,
    d = "abc",
    e = "abc",
)

"#,
        expect![[r#"
            24..33 "miniature": macro
            36..41 "macro": def macro(*args, **kwargs) -> Unknown
            64..69 "_impl": def _impl() -> None
            93..96 "\"a\"": Literal["a"]
            98..102 "attr": attr
            98..109 "attr.string": def string(*args, **kwargs) -> Unknown
            98..111 "attr.string()": Attribute
            121..124 "\"b\"": Literal["b"]
            126..130 "attr": attr
            126..137 "attr.string": def string(*args, **kwargs) -> Unknown
            126..139 "attr.string()": Attribute
            149..152 "\"c\"": Literal["c"]
            154..158 "attr": attr
            154..165 "attr.string": def string(*args, **kwargs) -> Unknown
            176..180 "True": Literal[True]
            154..181 "attr.string(mandatory=True)": Attribute
            191..194 "\"d\"": Literal["d"]
            196..200 "None": None
            83..207 "{\n        \"a\": attr.string(),\n        \"b\": attr.string(),\n        \"c\": attr.string(mandatory=True),\n        \"d\": None,\n    }": dict[string, Unknown]
            36..209 "macro(\n    implementation = _impl,\n    attrs = {\n        \"a\": attr.string(),\n        \"b\": attr.string(),\n        \"c\": attr.string(mandatory=True),\n        \"d\": None,\n    }\n)": macro
            211..220 "miniature": macro
            230..235 "\"abc\"": Literal["abc"]
            245..246 "1": Literal[1]
            256..261 "\"abc\"": Literal["abc"]
            271..276 "\"abc\"": Literal["abc"]
            211..279 "miniature(\n    a = \"abc\",\n    b = 1,\n    d = \"abc\",\n    e = \"abc\",\n)": None

            211..279 Argument missing for attribute(s) "name", "c"
            245..246 Argument of type "Literal[1]" cannot be assigned to parameter of type "string"
            256..261 Cannot set attribute "d"
        "#]],
    );
}

#[test]
fn test_macro_inherit_attrs_and_impl_params() {
    check_infer_with_options(
        r#"
def _base_impl(ctx):
    return ctx.attr.base_flag

base_rule = rule(
    implementation = _base_impl,
    attrs = {
        "base_flag": attr.bool(),
    },
)

def _macro_impl(name, visibility, base_flag, extra):
    name
    visibility
    base_flag
    extra

child_macro = macro(
    implementation = _macro_impl,
    inherit_attrs = base_rule,
    attrs = {
        "extra": attr.string(mandatory = True),
    },
)

def _child2_impl(name, extra):
    name
    extra

child2 = macro(
    implementation = _child2_impl,
    inherit_attrs = child_macro,
    attrs = {
        "base_flag": None,
    },
)

child2(name = "foo", base_flag = True, extra = 123)
"#,
        expect![[r#"
            33..36 "ctx": ctx
            33..41 "ctx.attr": struct
            33..51 "ctx.attr.base_flag": bool
            53..62 "base_rule": rule
            65..69 "rule": def rule(*args, **kwargs) -> Unknown
            92..102 "_base_impl": def _base_impl(ctx: ctx) -> bool
            126..137 "\"base_flag\"": Literal["base_flag"]
            139..143 "attr": attr
            139..148 "attr.bool": def bool(*args, **kwargs) -> Unknown
            139..150 "attr.bool()": Attribute
            116..157 "{\n        \"base_flag\": attr.bool(),\n    }": dict[string, Attribute]
            65..160 "rule(\n    implementation = _base_impl,\n    attrs = {\n        \"base_flag\": attr.bool(),\n    },\n)": rule
            219..223 "name": string
            228..238 "visibility": list[Label]
            243..252 "base_flag": bool
            257..262 "extra": string
            264..275 "child_macro": macro
            278..283 "macro": def macro(*args, **kwargs) -> Unknown
            306..317 "_macro_impl": def _macro_impl(name: string, visibility: list[Label], base_flag: bool, extra: string) -> None
            339..348 "base_rule": rule
            372..379 "\"extra\"": Literal["extra"]
            381..385 "attr": attr
            381..392 "attr.string": def string(*args, **kwargs) -> Unknown
            405..409 "True": Literal[True]
            381..410 "attr.string(mandatory = True)": Attribute
            362..417 "{\n        \"extra\": attr.string(mandatory = True),\n    }": dict[string, Attribute]
            278..420 "macro(\n    implementation = _macro_impl,\n    inherit_attrs = base_rule,\n    attrs = {\n        \"extra\": attr.string(mandatory = True),\n    },\n)": macro
            457..461 "name": string
            466..471 "extra": string
            473..479 "child2": macro
            482..487 "macro": def macro(*args, **kwargs) -> Unknown
            510..522 "_child2_impl": def _child2_impl(name: string, extra: string) -> None
            544..555 "child_macro": macro
            579..590 "\"base_flag\"": Literal["base_flag"]
            592..596 "None": None
            569..603 "{\n        \"base_flag\": None,\n    }": dict[string, None]
            482..606 "macro(\n    implementation = _child2_impl,\n    inherit_attrs = child_macro,\n    attrs = {\n        \"base_flag\": None,\n    },\n)": macro
            608..614 "child2": macro
            622..627 "\"foo\"": Literal["foo"]
            641..645 "True": Literal[True]
            655..658 "123": Literal[123]
            608..659 "child2(name = \"foo\", base_flag = True, extra = 123)": None

            641..645 Cannot set attribute "base_flag"
            655..658 Argument of type "Literal[123]" cannot be assigned to parameter of type "string"
        "#]],
        InferenceOptions {
            infer_ctx_attributes: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_rule_parent_and_subrule() {
    check_infer_with_options(
        r#"
def _parent_impl(ctx):
    return ctx.attr.p

parent_rule = rule(
    implementation = _parent_impl,
    attrs = {"p": attr.int()},
)

child_rule = rule(
    implementation = _parent_impl,
    parent = parent_rule,
    attrs = {"c": attr.string()},
)

child_rule(name = "t", p = "bad", c = 123)

def _sr_impl(subrule_ctx, x, _tool):
    subrule_ctx
    x
    _tool
    return 42

my_sr = subrule(
    implementation = _sr_impl,
    attrs = {"_tool": attr.label()},
)

r = my_sr(1)
r
"#,
        expect![[r#"
            35..38 "ctx": ctx
            35..43 "ctx.attr": struct
            35..45 "ctx.attr.p": int
            47..58 "parent_rule": rule
            61..65 "rule": def rule(*args, **kwargs) -> Unknown
            88..100 "_parent_impl": def _parent_impl(ctx: ctx) -> int
            115..118 "\"p\"": Literal["p"]
            120..124 "attr": attr
            120..128 "attr.int": def int(*args, **kwargs) -> Unknown
            120..130 "attr.int()": Attribute
            114..131 "{\"p\": attr.int()}": dict[string, Attribute]
            61..134 "rule(\n    implementation = _parent_impl,\n    attrs = {\"p\": attr.int()},\n)": rule
            136..146 "child_rule": rule
            149..153 "rule": def rule(*args, **kwargs) -> Unknown
            176..188 "_parent_impl": def _parent_impl(ctx: ctx) -> int
            203..214 "parent_rule": rule
            229..232 "\"c\"": Literal["c"]
            234..238 "attr": attr
            234..245 "attr.string": def string(*args, **kwargs) -> Unknown
            234..247 "attr.string()": Attribute
            228..248 "{\"c\": attr.string()}": dict[string, Attribute]
            149..251 "rule(\n    implementation = _parent_impl,\n    parent = parent_rule,\n    attrs = {\"c\": attr.string()},\n)": rule
            253..263 "child_rule": rule
            271..274 "\"t\"": Literal["t"]
            280..285 "\"bad\"": Literal["bad"]
            291..294 "123": Literal[123]
            253..295 "child_rule(name = \"t\", p = \"bad\", c = 123)": None
            338..349 "subrule_ctx": subrule_ctx
            354..355 "x": Unknown
            360..365 "_tool": Target
            377..379 "42": Literal[42]
            381..386 "my_sr": Subrule
            389..396 "subrule": def subrule(*args, **kwargs) -> Unknown
            419..427 "_sr_impl": def _sr_impl(subrule_ctx: subrule_ctx, x, _tool: Target) -> int
            442..449 "\"_tool\"": Literal["_tool"]
            451..455 "attr": attr
            451..461 "attr.label": def label(*args, **kwargs) -> Unknown
            451..463 "attr.label()": Attribute
            441..464 "{\"_tool\": attr.label()}": dict[string, Attribute]
            389..467 "subrule(\n    implementation = _sr_impl,\n    attrs = {\"_tool\": attr.label()},\n)": Subrule
            469..470 "r": int
            473..478 "my_sr": Subrule
            479..480 "1": Literal[1]
            473..481 "my_sr(1)": int
            482..483 "r": int

            280..285 Argument of type "Literal["bad"]" cannot be assigned to parameter of type "int"
            291..294 Argument of type "Literal[123]" cannot be assigned to parameter of type "string"
        "#]],
        InferenceOptions {
            infer_ctx_attributes: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_aspect_and_module_extension_impl_params() {
    check_infer_with_options(
        r#"
def _aspect_impl(target, ctx):
    target
    ctx
    return ctx.attr._tool

my_aspect = aspect(
    implementation = _aspect_impl,
    attrs = {"_tool": attr.label()},
)

def _ext_impl(module_ctx):
    module_ctx

my_ext = module_extension(
    implementation = _ext_impl,
)
"#,
        expect![[r#"
            36..42 "target": Target
            47..50 "ctx": ctx
            62..65 "ctx": ctx
            62..70 "ctx.attr": struct
            62..76 "ctx.attr._tool": Target
            78..87 "my_aspect": Aspect
            90..96 "aspect": def aspect(*args, **kwargs) -> Unknown
            119..131 "_aspect_impl": def _aspect_impl(target: Target, ctx: ctx) -> Target
            146..153 "\"_tool\"": Literal["_tool"]
            155..159 "attr": attr
            155..165 "attr.label": def label(*args, **kwargs) -> Unknown
            155..167 "attr.label()": Attribute
            145..168 "{\"_tool\": attr.label()}": dict[string, Attribute]
            90..171 "aspect(\n    implementation = _aspect_impl,\n    attrs = {\"_tool\": attr.label()},\n)": Aspect
            204..214 "module_ctx": module_ctx
            216..222 "my_ext": module_extension
            225..241 "module_extension": def module_extension(*args, **kwargs) -> Unknown
            264..273 "_ext_impl": def _ext_impl(module_ctx: module_ctx) -> None
            225..276 "module_extension(\n    implementation = _ext_impl,\n)": module_extension
        "#]],
        InferenceOptions {
            infer_ctx_attributes: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_simple_if_stmt() {
    check_infer_with_code_flow_analysis(
        r#"
cond = 1 < 2
def f():
    x = 0
    if cond:
        x = "less"
    x
"#,
        expect![[r#"
            1..5 "cond": bool
            8..9 "1": Literal[1]
            12..13 "2": Literal[2]
            8..13 "1 < 2": bool
            27..28 "x": Literal[0]
            31..32 "0": Literal[0]
            40..44 "cond": bool
            54..55 "x": Literal["less"]
            58..64 "\"less\"": Literal["less"]
            69..70 "x": string | int
        "#]],
    );
}

#[test]
fn test_infer_ctx_attrs() {
    check_infer_with_options(
        r#"
def _rule_impl(ctx):
    foo = ctx.file.foo
    srcs = ctx.attr.srcs

my_rule = rule(
    implementation = _rule_impl,
    attrs = {
        "srcs": attr.label_list(),
    },
)

def _repository_rule_impl(repository_ctx):
    srcs = repository_ctx.attr.srcs

my_rule = repository_rule(
    implementation = _repository_rule_impl,
    attrs = {
        "srcs": attr.label_list(),
    },
)
"#,
        expect![[r#"
            26..29 "foo": File
            32..35 "ctx": ctx
            32..40 "ctx.file": struct
            32..44 "ctx.file.foo": File
            49..53 "srcs": list[Target]
            56..59 "ctx": ctx
            56..64 "ctx.attr": struct
            56..69 "ctx.attr.srcs": list[Target]
            71..78 "my_rule": rule
            81..85 "rule": def rule(*args, **kwargs) -> Unknown
            108..118 "_rule_impl": def _rule_impl(ctx: ctx) -> None
            142..148 "\"srcs\"": Literal["srcs"]
            150..154 "attr": attr
            150..165 "attr.label_list": def label_list(*args, **kwargs) -> Unknown
            150..167 "attr.label_list()": Attribute
            132..174 "{\n        \"srcs\": attr.label_list(),\n    }": dict[string, Attribute]
            81..177 "rule(\n    implementation = _rule_impl,\n    attrs = {\n        \"srcs\": attr.label_list(),\n    },\n)": rule
            226..230 "srcs": list[Label]
            233..247 "repository_ctx": repository_ctx
            233..252 "repository_ctx.attr": struct
            233..257 "repository_ctx.attr.srcs": list[Label]
            259..266 "my_rule": repository_rule
            269..284 "repository_rule": def repository_rule(implementation: Unknown, attrs: dict[string, Unknown] | None = None, local: bool = None, environ: Sequence[string] = [], configure: bool = False, remotable: bool = False, doc: string | None = None) -> callable
            307..328 "_repository_rule_impl": def _repository_rule_impl(repository_ctx: repository_ctx) -> None
            352..358 "\"srcs\"": Literal["srcs"]
            360..364 "attr": attr
            360..375 "attr.label_list": def label_list(*args, **kwargs) -> Unknown
            360..377 "attr.label_list()": Attribute
            342..384 "{\n        \"srcs\": attr.label_list(),\n    }": dict[string, Attribute]
            269..387 "repository_rule(\n    implementation = _repository_rule_impl,\n    attrs = {\n        \"srcs\": attr.label_list(),\n    },\n)": repository_rule
        "#]],
        InferenceOptions {
            infer_ctx_attributes: true,
            use_code_flow_analysis: true,
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_infer_ctx_attrs_all() {
    check_infer_with_options(
        r#"
def _rule_impl(ctx):
    ctx.attr.a
    ctx.attr.b
    ctx.attr.c
    ctx.attr.d
    ctx.attr.e
    ctx.attr.f
    ctx.attr.g
    ctx.attr.h
    ctx.attr.i
    ctx.attr.j
    ctx.attr.k
    ctx.attr.l
    ctx.attr.m

my_rule = rule(
    implementation = _rule_impl,
    attrs = {
        "a": attr.bool(),
        "b": attr.int(),
        "c": attr.int_list(),
        "d": attr.label(),
        "e": attr.label_keyed_string_dict(),
        "f": attr.label_list(),
        "g": attr.output(),
        "h": attr.output_list(),
        "i": attr.string(),
        "j": attr.string_dict(),
        "k": attr.string_keyed_label_dict(),
        "l": attr.string_list(),
        "m": attr.string_list_dict(),
    },
)
"#,
        expect![[r#"
            26..29 "ctx": ctx
            26..34 "ctx.attr": struct
            26..36 "ctx.attr.a": bool
            41..44 "ctx": ctx
            41..49 "ctx.attr": struct
            41..51 "ctx.attr.b": int
            56..59 "ctx": ctx
            56..64 "ctx.attr": struct
            56..66 "ctx.attr.c": list[int]
            71..74 "ctx": ctx
            71..79 "ctx.attr": struct
            71..81 "ctx.attr.d": Target
            86..89 "ctx": ctx
            86..94 "ctx.attr": struct
            86..96 "ctx.attr.e": dict[Target, string]
            101..104 "ctx": ctx
            101..109 "ctx.attr": struct
            101..111 "ctx.attr.f": list[Target]
            116..119 "ctx": ctx
            116..124 "ctx.attr": struct
            116..126 "ctx.attr.g": Unknown
            131..134 "ctx": ctx
            131..139 "ctx.attr": struct
            131..141 "ctx.attr.h": list[Unknown]
            146..149 "ctx": ctx
            146..154 "ctx.attr": struct
            146..156 "ctx.attr.i": string
            161..164 "ctx": ctx
            161..169 "ctx.attr": struct
            161..171 "ctx.attr.j": dict[string, string]
            176..179 "ctx": ctx
            176..184 "ctx.attr": struct
            176..186 "ctx.attr.k": dict[string, Target]
            191..194 "ctx": ctx
            191..199 "ctx.attr": struct
            191..201 "ctx.attr.l": list[string]
            206..209 "ctx": ctx
            206..214 "ctx.attr": struct
            206..216 "ctx.attr.m": dict[string, list[string]]
            218..225 "my_rule": rule
            228..232 "rule": def rule(*args, **kwargs) -> Unknown
            255..265 "_rule_impl": def _rule_impl(ctx: ctx) -> None
            289..292 "\"a\"": Literal["a"]
            294..298 "attr": attr
            294..303 "attr.bool": def bool(*args, **kwargs) -> Unknown
            294..305 "attr.bool()": Attribute
            315..318 "\"b\"": Literal["b"]
            320..324 "attr": attr
            320..328 "attr.int": def int(*args, **kwargs) -> Unknown
            320..330 "attr.int()": Attribute
            340..343 "\"c\"": Literal["c"]
            345..349 "attr": attr
            345..358 "attr.int_list": def int_list(*args, **kwargs) -> Unknown
            345..360 "attr.int_list()": Attribute
            370..373 "\"d\"": Literal["d"]
            375..379 "attr": attr
            375..385 "attr.label": def label(*args, **kwargs) -> Unknown
            375..387 "attr.label()": Attribute
            397..400 "\"e\"": Literal["e"]
            402..406 "attr": attr
            402..430 "attr.label_keyed_string_dict": def label_keyed_string_dict(*args, **kwargs) -> Unknown
            402..432 "attr.label_keyed_string_dict()": Attribute
            442..445 "\"f\"": Literal["f"]
            447..451 "attr": attr
            447..462 "attr.label_list": def label_list(*args, **kwargs) -> Unknown
            447..464 "attr.label_list()": Attribute
            474..477 "\"g\"": Literal["g"]
            479..483 "attr": attr
            479..490 "attr.output": def output(*args, **kwargs) -> Unknown
            479..492 "attr.output()": Attribute
            502..505 "\"h\"": Literal["h"]
            507..511 "attr": attr
            507..523 "attr.output_list": def output_list(*args, **kwargs) -> Unknown
            507..525 "attr.output_list()": Attribute
            535..538 "\"i\"": Literal["i"]
            540..544 "attr": attr
            540..551 "attr.string": def string(*args, **kwargs) -> Unknown
            540..553 "attr.string()": Attribute
            563..566 "\"j\"": Literal["j"]
            568..572 "attr": attr
            568..584 "attr.string_dict": def string_dict(*args, **kwargs) -> Unknown
            568..586 "attr.string_dict()": Attribute
            596..599 "\"k\"": Literal["k"]
            601..605 "attr": attr
            601..629 "attr.string_keyed_label_dict": def string_keyed_label_dict(*args, **kwargs) -> Unknown
            601..631 "attr.string_keyed_label_dict()": Attribute
            641..644 "\"l\"": Literal["l"]
            646..650 "attr": attr
            646..662 "attr.string_list": def string_list(*args, **kwargs) -> Unknown
            646..664 "attr.string_list()": Attribute
            674..677 "\"m\"": Literal["m"]
            679..683 "attr": attr
            679..700 "attr.string_list_dict": def string_list_dict(*args, **kwargs) -> Unknown
            679..702 "attr.string_list_dict()": Attribute
            279..709 "{\n        \"a\": attr.bool(),\n        \"b\": attr.int(),\n        \"c\": attr.int_list(),\n        \"d\": attr.label(),\n        \"e\": attr.label_keyed_string_dict(),\n        \"f\": attr.label_list(),\n        \"g\": attr.output(),\n        \"h\": attr.output_list(),\n        \"i\": attr.string(),\n        \"j\": attr.string_dict(),\n        \"k\": attr.string_keyed_label_dict(),\n        \"l\": attr.string_list(),\n        \"m\": attr.string_list_dict(),\n    }": dict[string, Attribute]
            228..712 "rule(\n    implementation = _rule_impl,\n    attrs = {\n        \"a\": attr.bool(),\n        \"b\": attr.int(),\n        \"c\": attr.int_list(),\n        \"d\": attr.label(),\n        \"e\": attr.label_keyed_string_dict(),\n        \"f\": attr.label_list(),\n        \"g\": attr.output(),\n        \"h\": attr.output_list(),\n        \"i\": attr.string(),\n        \"j\": attr.string_dict(),\n        \"k\": attr.string_keyed_label_dict(),\n        \"l\": attr.string_list(),\n        \"m\": attr.string_list_dict(),\n    },\n)": rule
        "#]],
        InferenceOptions {
            infer_ctx_attributes: true,
            use_code_flow_analysis: true,
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_infer_ctx_attrs_repository_rule() {
    check_infer_with_options(
        r#"
def _rule_impl(ctx):
    ctx.attr.a
    ctx.attr.b
    ctx.attr.c
    ctx.attr.d

my_rule = repository_rule(
    implementation = _rule_impl,
    attrs = {
        "a": attr.label(),
        "b": attr.label_keyed_string_dict(),
        "c": attr.label_list(),
        "d": attr.string_keyed_label_dict(),
    },
)
"#,
        expect![[r#"
            26..29 "ctx": repository_ctx
            26..34 "ctx.attr": struct
            26..36 "ctx.attr.a": Label
            41..44 "ctx": repository_ctx
            41..49 "ctx.attr": struct
            41..51 "ctx.attr.b": dict[Label, string]
            56..59 "ctx": repository_ctx
            56..64 "ctx.attr": struct
            56..66 "ctx.attr.c": list[Label]
            71..74 "ctx": repository_ctx
            71..79 "ctx.attr": struct
            71..81 "ctx.attr.d": dict[string, Label]
            83..90 "my_rule": repository_rule
            93..108 "repository_rule": def repository_rule(implementation: Unknown, attrs: dict[string, Unknown] | None = None, local: bool = None, environ: Sequence[string] = [], configure: bool = False, remotable: bool = False, doc: string | None = None) -> callable
            131..141 "_rule_impl": def _rule_impl(ctx: repository_ctx) -> None
            165..168 "\"a\"": Literal["a"]
            170..174 "attr": attr
            170..180 "attr.label": def label(*args, **kwargs) -> Unknown
            170..182 "attr.label()": Attribute
            192..195 "\"b\"": Literal["b"]
            197..201 "attr": attr
            197..225 "attr.label_keyed_string_dict": def label_keyed_string_dict(*args, **kwargs) -> Unknown
            197..227 "attr.label_keyed_string_dict()": Attribute
            237..240 "\"c\"": Literal["c"]
            242..246 "attr": attr
            242..257 "attr.label_list": def label_list(*args, **kwargs) -> Unknown
            242..259 "attr.label_list()": Attribute
            269..272 "\"d\"": Literal["d"]
            274..278 "attr": attr
            274..302 "attr.string_keyed_label_dict": def string_keyed_label_dict(*args, **kwargs) -> Unknown
            274..304 "attr.string_keyed_label_dict()": Attribute
            155..311 "{\n        \"a\": attr.label(),\n        \"b\": attr.label_keyed_string_dict(),\n        \"c\": attr.label_list(),\n        \"d\": attr.string_keyed_label_dict(),\n    }": dict[string, Attribute]
            93..314 "repository_rule(\n    implementation = _rule_impl,\n    attrs = {\n        \"a\": attr.label(),\n        \"b\": attr.label_keyed_string_dict(),\n        \"c\": attr.label_list(),\n        \"d\": attr.string_keyed_label_dict(),\n    },\n)": repository_rule
        "#]],
        InferenceOptions {
            infer_ctx_attributes: true,
            use_code_flow_analysis: true,
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_infer_ctx_attrs_disabled() {
    check_infer_with_options(
        r#"
def _rule_impl(ctx):
    foo = ctx.file.foo
    srcs = ctx.attr.srcs

my_rule = rule(
    implementation = _rule_impl,
    attrs = {
        "srcs": attr.label_list(),
    },
)    
"#,
        expect![[r#"
            26..29 "foo": Unknown
            32..35 "ctx": Unknown
            32..40 "ctx.file": Unknown
            32..44 "ctx.file.foo": Unknown
            49..53 "srcs": Unknown
            56..59 "ctx": Unknown
            56..64 "ctx.attr": Unknown
            56..69 "ctx.attr.srcs": Unknown
            71..78 "my_rule": rule
            81..85 "rule": def rule(*args, **kwargs) -> Unknown
            108..118 "_rule_impl": def _rule_impl(ctx) -> None
            142..148 "\"srcs\"": Literal["srcs"]
            150..154 "attr": attr
            150..165 "attr.label_list": def label_list(*args, **kwargs) -> Unknown
            150..167 "attr.label_list()": Attribute
            132..174 "{\n        \"srcs\": attr.label_list(),\n    }": dict[string, Attribute]
            81..177 "rule(\n    implementation = _rule_impl,\n    attrs = {\n        \"srcs\": attr.label_list(),\n    },\n)": rule
        "#]],
        InferenceOptions {
            infer_ctx_attributes: false,
            allow_unused_definitions: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_rule_attr_typecheck() {
    check_infer(
        r#"
def _foo_impl(ctx):
    pass

foo = rule(
    implementation = _foo_impl,
    attrs = {
        "bar": attr.string(),
        "baz": attr.int(),
    },
)

foo(
    name = "foo",
    bar = "bar",
    baz = "baz",
)
"#,
        expect![[r#"
            31..34 "foo": rule
            37..41 "rule": def rule(*args, **kwargs) -> Unknown
            64..73 "_foo_impl": def _foo_impl(ctx: ctx) -> None
            97..102 "\"bar\"": Literal["bar"]
            104..108 "attr": attr
            104..115 "attr.string": def string(*args, **kwargs) -> Unknown
            104..117 "attr.string()": Attribute
            127..132 "\"baz\"": Literal["baz"]
            134..138 "attr": attr
            134..142 "attr.int": def int(*args, **kwargs) -> Unknown
            134..144 "attr.int()": Attribute
            87..151 "{\n        \"bar\": attr.string(),\n        \"baz\": attr.int(),\n    }": dict[string, Attribute]
            37..154 "rule(\n    implementation = _foo_impl,\n    attrs = {\n        \"bar\": attr.string(),\n        \"baz\": attr.int(),\n    },\n)": rule
            156..159 "foo": rule
            172..177 "\"foo\"": Literal["foo"]
            189..194 "\"bar\"": Literal["bar"]
            206..211 "\"baz\"": Literal["baz"]
            156..214 "foo(\n    name = \"foo\",\n    bar = \"bar\",\n    baz = \"baz\",\n)": None

            206..211 Argument of type "Literal["baz"]" cannot be assigned to parameter of type "int"
        "#]],
    );
}

#[test]
fn test_if_elif_stmt() {
    check_infer_with_code_flow_analysis(
        r#"
cond = 1 < 2
def f():
    x = 0
    if cond:
        x = "less"
    elif cond:
        x = 1.
    x
"#,
        expect![[r#"
            1..5 "cond": bool
            8..9 "1": Literal[1]
            12..13 "2": Literal[2]
            8..13 "1 < 2": bool
            27..28 "x": Literal[0]
            31..32 "0": Literal[0]
            40..44 "cond": bool
            54..55 "x": Literal["less"]
            58..64 "\"less\"": Literal["less"]
            74..78 "cond": bool
            88..89 "x": float
            92..94 "1.": float
            99..100 "x": string | float | int
        "#]],
    );
}

#[test]
fn test_builtin_provider() {
    check_infer(
        r#"
default_info = DefaultInfo()
default_info.file    

flag_info = config_common.FeatureFlagInfo()
flag_info.value

py_info = PyInfo()
py_info.field1

def f(info):
    # type: (CcInfo) -> None
    info
"#,
        expect![[r#"
            1..13 "default_info": DefaultInfo
            16..27 "DefaultInfo": Provider[DefaultInfo]
            16..29 "DefaultInfo()": DefaultInfo
            30..42 "default_info": DefaultInfo
            30..47 "default_info.file": string
            53..62 "flag_info": FeatureFlagInfo
            65..78 "config_common": config_common
            65..94 "config_common.FeatureFlagInfo": Provider[FeatureFlagInfo]
            65..96 "config_common.FeatureFlagInfo()": FeatureFlagInfo
            97..106 "flag_info": FeatureFlagInfo
            97..112 "flag_info.value": string
            114..121 "py_info": PyInfo
            124..130 "PyInfo": Provider[PyInfo]
            124..132 "PyInfo()": PyInfo
            133..140 "py_info": PyInfo
            133..147 "py_info.field1": string
            195..199 "info": CcInfo
        "#]],
    );
}

#[test]
fn test_tuple_type_comments() {
    check_infer(
        r#"
a = (1, 2) # type: tuple[int, ...]
b = (1, 2) # type: ...
c = (1, 2) # type: list[...]
d = (1, 2) # type: tuple[...]
e = (1, 2) # type: tuple[int, ..., int]
"#,
        expect![[r#"
            1..2 "a": tuple[int, ...]
            6..7 "1": Literal[1]
            9..10 "2": Literal[2]
            5..11 "(1, 2)": tuple[Literal[1], Literal[2]]
            36..37 "b": tuple[Literal[1], Literal[2]]
            41..42 "1": Literal[1]
            44..45 "2": Literal[2]
            40..46 "(1, 2)": tuple[Literal[1], Literal[2]]
            59..60 "c": tuple[Literal[1], Literal[2]]
            64..65 "1": Literal[1]
            67..68 "2": Literal[2]
            63..69 "(1, 2)": tuple[Literal[1], Literal[2]]
            88..89 "d": tuple[Literal[1], Literal[2]]
            93..94 "1": Literal[1]
            96..97 "2": Literal[2]
            92..98 "(1, 2)": tuple[Literal[1], Literal[2]]
            118..119 "e": tuple[Literal[1], Literal[2]]
            123..124 "1": Literal[1]
            126..127 "2": Literal[2]
            122..128 "(1, 2)": tuple[Literal[1], Literal[2]]

            47..58 "..." is not allowed in this context
            70..87 "..." is not allowed in this context
            99..117 "..." is not allowed in this context
            129..157 "..." is not allowed in this context
        "#]],
    );
}

#[test]
fn test_logic_operators() {
    check_infer(
        r#"
x = 3 # type: int
greeting = "hello" # type: string

True or False
False or []
0 or []
None or []
() or []
True or greeting
x or greeting

True and False
False and []
0 and []
None and []
() and []
True and greeting
x and greeting
"#,
        expect![[r#"
            1..2 "x": int
            5..6 "3": Literal[3]
            19..27 "greeting": string
            30..37 "\"hello\"": Literal["hello"]
            54..58 "True": Literal[True]
            62..67 "False": Literal[False]
            54..67 "True or False": Literal[True]
            68..73 "False": Literal[False]
            77..79 "[]": list[Unknown]
            68..79 "False or []": list[Unknown]
            80..81 "0": Literal[0]
            85..87 "[]": list[Unknown]
            80..87 "0 or []": list[Unknown]
            88..92 "None": None
            96..98 "[]": list[Unknown]
            88..98 "None or []": list[Unknown]
            99..101 "()": tuple[]
            105..107 "[]": list[Unknown]
            99..107 "() or []": list[Unknown]
            108..112 "True": Literal[True]
            116..124 "greeting": string
            108..124 "True or greeting": bool | string
            125..126 "x": int
            130..138 "greeting": string
            125..138 "x or greeting": int | string
            140..144 "True": Literal[True]
            149..154 "False": Literal[False]
            140..154 "True and False": Literal[False]
            155..160 "False": Literal[False]
            165..167 "[]": list[Unknown]
            155..167 "False and []": Literal[False]
            168..169 "0": Literal[0]
            174..176 "[]": list[Unknown]
            168..176 "0 and []": Literal[0]
            177..181 "None": None
            186..188 "[]": list[Unknown]
            177..188 "None and []": None
            189..191 "()": tuple[]
            196..198 "[]": list[Unknown]
            189..198 "() and []": tuple[]
            199..203 "True": Literal[True]
            208..216 "greeting": string
            199..216 "True and greeting": bool | string
            217..218 "x": int
            223..231 "greeting": string
            217..231 "x and greeting": int | string
        "#]],
    );
}

#[test]
fn test_lambda() {
    check_infer(
        r#"
lambda x, y, z: x + y + z
"#,
        expect![[r#"
            17..18 "x": Unknown
            21..22 "y": Unknown
            17..22 "x + y": Unknown
            25..26 "z": Unknown
            17..26 "x + y + z": Unknown
            1..26 "lambda x, y, z: x + y + z": def lambda(x, y, z) -> Unknown
        "#]],
    );
}

#[test]
fn test_bad_assignments() {
    check_infer(
        r#"
attr.string = 123
"foo".capitalize = 123
d = {} # type: dict[string, string]
d["foo"] = 1
"#,
        expect![[r#"
            1..5 "attr": attr
            1..12 "attr.string": def string(*args, **kwargs) -> Unknown
            15..18 "123": Literal[123]
            19..24 "\"foo\"": Literal["foo"]
            19..35 "\"foo\".capitalize": def capitalize() -> string
            38..41 "123": Literal[123]
            42..43 "d": dict[string, string]
            46..48 "{}": dict[Unknown, Unknown]
            78..79 "d": dict[string, string]
            80..85 "\"foo\"": Literal["foo"]
            78..86 "d[\"foo\"]": string
            89..90 "1": Literal[1]

            1..12 Cannot assign to field "string" for immutable type "attr"
            19..35 Cannot reassign to method "capitalize" of type "Literal["foo"]"
            78..86 Cannot use value of type "Literal[1]" as type "string" in assignment
        "#]],
    );
}

#[test]
fn test_fail_deprecated_args() {
    check_infer(
        r#"
fail(msg = "foo", attr = "bar")
"#,
        expect![[r#"
            1..5 "fail": def fail(msg: string = None, attr: string = None, sep: Literal[" "] = None, *args: Any) -> Never
            12..17 "\"foo\"": Literal["foo"]
            26..31 "\"bar\"": Literal["bar"]
            1..32 "fail(msg = \"foo\", attr = \"bar\")": Never

            6..9 Argument "msg" is deprecated
            19..23 Argument "attr" is deprecated
        "#]],
    );
}

#[test]
fn test_if_else_stmts() {
    check_infer_with_code_flow_analysis(
        r#"
cond = 1 < 2
def f():
    x = 0
    if cond:
        x = "less"
    else:
        x = 1.
    x
"#,
        expect![[r#"
            1..5 "cond": bool
            8..9 "1": Literal[1]
            12..13 "2": Literal[2]
            8..13 "1 < 2": bool
            27..28 "x": Literal[0]
            31..32 "0": Literal[0]
            40..44 "cond": bool
            54..55 "x": Literal["less"]
            58..64 "\"less\"": Literal["less"]
            83..84 "x": float
            87..89 "1.": float
            94..95 "x": string | float
        "#]],
    );
}

#[test]
fn test_nested_if_stmts() {
    check_infer_with_code_flow_analysis(
        r#"
cond = 1 < 2
def f():
    x = 0
    if cond:
        x = "less"
    else:
        if cond:
            x = 1.
        elif cond:
            x = b""
        x
        if cond:
            x = True
        x
    x
"#,
        expect![[r#"
            1..5 "cond": bool
            8..9 "1": Literal[1]
            12..13 "2": Literal[2]
            8..13 "1 < 2": bool
            27..28 "x": Literal[0]
            31..32 "0": Literal[0]
            40..44 "cond": bool
            54..55 "x": Literal["less"]
            58..64 "\"less\"": Literal["less"]
            86..90 "cond": bool
            104..105 "x": float
            108..110 "1.": float
            124..128 "cond": bool
            142..143 "x": bytes
            146..149 "b\"\"": bytes
            158..159 "x": float | bytes | int
            171..175 "cond": bool
            189..190 "x": Literal[True]
            193..197 "True": Literal[True]
            206..207 "x": bool | float | bytes | int
            212..213 "x": string | bool | float | bytes | int
        "#]],
    );
}

#[test]
fn test_possibly_unbound() {
    check_infer_with_code_flow_analysis(
        r#"
def f():
    if 1 < 2:
        x = 1
    x
"#,
        expect![[r#"
            17..18 "1": Literal[1]
            21..22 "2": Literal[2]
            17..22 "1 < 2": bool
            32..33 "x": Literal[1]
            36..37 "1": Literal[1]
            42..43 "x": int | Unbound

            42..43 "x" is possibly unbound
        "#]],
    );
}

#[test]
fn test_unreachable() {
    check_infer_with_code_flow_analysis(
        r#"
def f():
    for x in 1, 2, 3:
        break
        y = 1
        y

def g():
    for x in 1, 2, 3:
        continue
        z = 2
        z

def h():
    for x in 1, 2, 3:
        if x < 1:
            y = 1
            break
        else:
            y = "one"
            break
        y
"#,
        expect![[r#"
            18..19 "x": int
            23..24 "1": Literal[1]
            26..27 "2": Literal[2]
            29..30 "3": Literal[3]
            23..30 "1, 2, 3": tuple[Literal[1], Literal[2], Literal[3]]
            54..55 "y": Never
            58..59 "1": Literal[1]
            68..69 "y": Never
            88..89 "x": int
            93..94 "1": Literal[1]
            96..97 "2": Literal[2]
            99..100 "3": Literal[3]
            93..100 "1, 2, 3": tuple[Literal[1], Literal[2], Literal[3]]
            127..128 "z": Never
            131..132 "2": Literal[2]
            141..142 "z": Never
            161..162 "x": int
            166..167 "1": Literal[1]
            169..170 "2": Literal[2]
            172..173 "3": Literal[3]
            166..173 "1, 2, 3": tuple[Literal[1], Literal[2], Literal[3]]
            186..187 "x": int
            190..191 "1": Literal[1]
            186..191 "x < 1": bool
            205..206 "y": Literal[1]
            209..210 "1": Literal[1]
            255..256 "y": Literal["one"]
            259..264 "\"one\"": Literal["one"]
            291..292 "y": Never

            54..69 Code is unreachable
            127..142 Code is unreachable
            291..292 Code is unreachable
        "#]],
    );
}

#[test]
fn test_for() {
    check_infer_with_code_flow_analysis(
        r#"
def f():
    x = 1
    for y in 1, 2, 3:
        x = "one"
    x
"#,
        expect![[r#"
            14..15 "x": Literal[1]
            18..19 "1": Literal[1]
            28..29 "y": int
            33..34 "1": Literal[1]
            36..37 "2": Literal[2]
            39..40 "3": Literal[3]
            33..40 "1, 2, 3": tuple[Literal[1], Literal[2], Literal[3]]
            50..51 "x": Literal["one"]
            54..59 "\"one\"": Literal["one"]
            64..65 "x": int | string
        "#]],
    );
}

#[test]
fn test_unused_definitions() {
    check_infer_with_unused_definitions(
        r#"
x = 1
x = 2
_y = []

def foo():
    x = 123
    y = "foo"
    y = y + "bar"

    def bar():
        pass

    def baz():
        pass

    baz()

def _foo():
    pass

def _bar():
    pass

_bar()

def baz():
    if True:
        x = 1
    else:
        x = 2
    print(x)
    _ = 123
    a, b = 3, 4
    (d, (e, f)) = 123
"#,
        expect![[r#"
            1..2 "x": Literal[1]
            5..6 "1": Literal[1]
            7..8 "x": Literal[2]
            11..12 "2": Literal[2]
            13..15 "_y": list[Unknown]
            18..20 "[]": list[Unknown]
            37..38 "x": Literal[123]
            41..44 "123": Literal[123]
            49..50 "y": Literal["foo"]
            53..58 "\"foo\"": Literal["foo"]
            63..64 "y": Literal["foobar"]
            67..68 "y": Literal["foo"]
            71..76 "\"bar\"": Literal["bar"]
            67..76 "y + \"bar\"": Literal["foobar"]
            140..143 "baz": def baz() -> None
            140..145 "baz()": None
            191..195 "_bar": def _bar() -> None
            191..197 "_bar()": None
            217..221 "True": Literal[True]
            231..232 "x": Literal[1]
            235..236 "1": Literal[1]
            255..256 "x": Literal[2]
            259..260 "2": Literal[2]
            265..270 "print": def print(*args: Any, sep: string = None) -> None
            271..272 "x": int
            265..273 "print(x)": None
            278..279 "_": Literal[123]
            282..285 "123": Literal[123]
            290..291 "a": Literal[3]
            293..294 "b": Literal[4]
            290..294 "a, b": tuple[Literal[3], Literal[4]]
            297..298 "3": Literal[3]
            300..301 "4": Literal[4]
            297..301 "3, 4": tuple[Literal[3], Literal[4]]
            307..308 "d": Unknown
            311..312 "e": Unknown
            314..315 "f": Unknown
            310..316 "(e, f)": Unknown
            306..317 "(d, (e, f))": tuple[Unknown, Unknown]
            320..323 "123": Literal[123]

            13..15 "_y" is not accessed
            37..38 "x" is not accessed
            63..64 "y" is not accessed
            86..89 "bar" is not accessed
            151..155 "_foo" is not accessed
            290..291 "a" is not accessed
            293..294 "b" is not accessed
            307..308 "d" is not accessed
            311..312 "e" is not accessed
            314..315 "f" is not accessed
            320..323 Type "Literal[123]" is not iterable
        "#]],
    );
}

#[test]
fn test_unreachable_fail() {
    check_infer_with_code_flow_analysis(
        r#"
def foo():
    if 1 < 2:
        x = "abc"
    elif 2 < 1:
        x = 0
    else:
        fail()
    x

x = 123
fail("hehe")
y = 234
"#,
        expect![[r#"
            19..20 "1": Literal[1]
            23..24 "2": Literal[2]
            19..24 "1 < 2": bool
            34..35 "x": Literal["abc"]
            38..43 "\"abc\"": Literal["abc"]
            53..54 "2": Literal[2]
            57..58 "1": Literal[1]
            53..58 "2 < 1": bool
            68..69 "x": Literal[0]
            72..73 "0": Literal[0]
            92..96 "fail": def fail(msg: string = None, attr: string = None, sep: Literal[" "] = None, *args: Any) -> Never
            92..98 "fail()": Never
            103..104 "x": string | int
            106..107 "x": Literal[123]
            110..113 "123": Literal[123]
            114..118 "fail": def fail(msg: string = None, attr: string = None, sep: Literal[" "] = None, *args: Any) -> Never
            119..125 "\"hehe\"": Literal["hehe"]
            114..126 "fail(\"hehe\")": Never
            127..128 "y": Literal[234]
            131..134 "234": Literal[234]

            127..134 Code is unreachable
        "#]],
    );
}

#[test]
fn test_definitions_beyond_current_scope() {
    check_infer_with_code_flow_analysis(
        r#"
foo = 123
[x + foo for x in [1, 2, 3]]
lambda x: x + foo
def f():
    foo
    y = 1
    maybe = 123
    def bar():
        foo + y
        maybe
    maybe = "abc"
"#,
        expect![[r#"
            1..4 "foo": Literal[123]
            7..10 "123": Literal[123]
            12..13 "x": int
            16..19 "foo": int
            12..19 "x + foo": int
            24..25 "x": int
            30..31 "1": Literal[1]
            33..34 "2": Literal[2]
            36..37 "3": Literal[3]
            29..38 "[1, 2, 3]": list[int]
            11..39 "[x + foo for x in [1, 2, 3]]": list[int]
            50..51 "x": int
            54..57 "foo": int
            50..57 "x + foo": int
            40..57 "lambda x: x + foo": def lambda(x: int) -> int
            71..74 "foo": int
            79..80 "y": Literal[1]
            83..84 "1": Literal[1]
            89..94 "maybe": Literal[123]
            97..100 "123": Literal[123]
            124..127 "foo": int
            130..131 "y": int
            124..131 "foo + y": int
            140..145 "maybe": string | int
            150..155 "maybe": Literal["abc"]
            158..163 "\"abc\"": Literal["abc"]
        "#]],
    );
}

#[test]
fn test_select_type_unwrapping() {
    check_infer(
        r#"
x = select({"//a": ["hello"], "//conditions:default": ["world"]}) + ["!"]
x
"#,
        expect![[r#"
            1..2 "x": list[string]
            5..11 "select": def select(*args, **kwargs) -> Unknown
            13..18 "\"//a\"": Literal["//a"]
            21..28 "\"hello\"": Literal["hello"]
            20..29 "[\"hello\"]": list[string]
            31..53 "\"//conditions:default\"": Literal["//conditions:default"]
            56..63 "\"world\"": Literal["world"]
            55..64 "[\"world\"]": list[string]
            12..65 "{\"//a\": [\"hello\"], \"//conditions:default\": [\"world\"]}": dict[string, list[string]]
            5..66 "select({\"//a\": [\"hello\"], \"//conditions:default\": [\"world\"]})": list[string]
            70..73 "\"!\"": Literal["!"]
            69..74 "[\"!\"]": list[string]
            5..74 "select({\"//a\": [\"hello\"], \"//conditions:default\": [\"world\"]}) + [\"!\"]": list[string]
            75..76 "x": list[string]
        "#]],
    );
}

#[test]
fn test_assign_int_literal_to_bool() {
    let db = TestDatabaseBuilder::default().build();

    assert!(assign_tys(&db, &TyKind::Int(Some(1)).intern(), &Ty::bool()));
    assert!(assign_tys(&db, &TyKind::Int(Some(0)).intern(), &Ty::bool()));
}

#[test]
fn test_scl_and_vendor_api_context() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    let mut db = builder.build();

    let scl_file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Scl,
            is_external: false,
        },
        "x = len([1, 2])\ny = rule()\n".to_string(),
    );
    let vendor_file = db.create_file(
        FileId(1),
        FileInfo {
            api_context: APIContext::Vendor,
            is_external: false,
        },
        "ignore(\"@foo\")\n".to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let scl_scope = sema.scope_for_module(scl_file);
    assert!(
        !scl_scope
            .resolve_name(&crate::Name::from_str("len"))
            .is_empty()
    );
    assert!(
        scl_scope
            .resolve_name(&crate::Name::from_str("rule"))
            .is_empty()
    );

    let vendor_scope = sema.scope_for_module(vendor_file);
    assert!(
        vendor_scope
            .resolve_name(&crate::Name::from_str("rule"))
            .is_empty()
    );
}

#[test]
fn test_infer_func_return_types() {
    check_infer(
        r#"
def no_ret():
    pass

def single_ret():
    return "hello"

def multi_ret(flag):
    if flag:
        return 1
    return "a"

def fallthrough(flag):
    if flag:
        return 1

def bare_ret(flag):
    if flag:
        return
    return 1

def exhaustive(flag):
    if flag:
        return 1
    else:
        return "b"

def with_fail(flag):
    if flag:
        return 1
    fail("bad")

def always_fail():
    fail("boom")

def self_rec(n):
    if n:
        return self_rec(0)
    return 1

def mutual_a(n):
    return mutual_b(n)

def mutual_b(n):
    return mutual_a(n)

def explicit_unknown():
    # type: () -> Unknown
    return 1

f = lambda x: x + 1

r1 = no_ret()
r2 = single_ret()
r3 = multi_ret(True)
r4 = fallthrough(True)
r5 = bare_ret(True)
r6 = exhaustive(True)
r7 = with_fail(True)
r8 = self_rec(1)
r9 = mutual_a(1)
r10 = explicit_unknown()
r11 = f(2)
"#,
        expect![[r#"
            54..61 "\"hello\"": Literal["hello"]
            91..95 "flag": bool
            112..113 "1": Literal[1]
            125..128 "\"a\"": Literal["a"]
            160..164 "flag": bool
            181..182 "1": Literal[1]
            211..215 "flag": bool
            243..244 "1": Literal[1]
            275..279 "flag": bool
            296..297 "1": Literal[1]
            323..326 "\"b\"": Literal["b"]
            356..360 "flag": bool
            377..378 "1": Literal[1]
            383..387 "fail": def fail(msg: string = None, attr: string = None, sep: Literal[" "] = None, *args: Any) -> Never
            388..393 "\"bad\"": Literal["bad"]
            383..394 "fail(\"bad\")": Never
            419..423 "fail": def fail(msg: string = None, attr: string = None, sep: Literal[" "] = None, *args: Any) -> Never
            424..430 "\"boom\"": Literal["boom"]
            419..431 "fail(\"boom\")": Never
            457..458 "n": int
            475..483 "self_rec": def self_rec(n: int) -> Unknown | int
            484..485 "0": Literal[0]
            475..486 "self_rec(0)": Unknown
            498..499 "1": Literal[1]
            529..537 "mutual_b": def mutual_b(n: int) -> Unknown
            538..539 "n": int
            529..540 "mutual_b(n)": Unknown
            570..578 "mutual_a": def mutual_a(n: int) -> Unknown
            579..580 "n": int
            570..581 "mutual_a(n)": Unknown
            644..645 "1": Literal[1]
            647..648 "f": def lambda(x: int) -> int
            661..662 "x": int
            665..666 "1": Literal[1]
            661..666 "x + 1": int
            651..666 "lambda x: x + 1": def lambda(x: int) -> int
            668..670 "r1": None
            673..679 "no_ret": def no_ret() -> None
            673..681 "no_ret()": None
            682..684 "r2": string
            687..697 "single_ret": def single_ret() -> string
            687..699 "single_ret()": string
            700..702 "r3": int | string
            705..714 "multi_ret": def multi_ret(flag: bool) -> int | string
            715..719 "True": Literal[True]
            705..720 "multi_ret(True)": int | string
            721..723 "r4": int | None
            726..737 "fallthrough": def fallthrough(flag: bool) -> int | None
            738..742 "True": Literal[True]
            726..743 "fallthrough(True)": int | None
            744..746 "r5": int | None
            749..757 "bare_ret": def bare_ret(flag: bool) -> int | None
            758..762 "True": Literal[True]
            749..763 "bare_ret(True)": int | None
            764..766 "r6": int | string
            769..779 "exhaustive": def exhaustive(flag: bool) -> int | string
            780..784 "True": Literal[True]
            769..785 "exhaustive(True)": int | string
            786..788 "r7": int
            791..800 "with_fail": def with_fail(flag: bool) -> int
            801..805 "True": Literal[True]
            791..806 "with_fail(True)": int
            807..809 "r8": Unknown | int
            812..820 "self_rec": def self_rec(n: int) -> Unknown | int
            821..822 "1": Literal[1]
            812..823 "self_rec(1)": Unknown | int
            824..826 "r9": Unknown
            829..837 "mutual_a": def mutual_a(n: int) -> Unknown
            838..839 "1": Literal[1]
            829..840 "mutual_a(1)": Unknown
            841..844 "r10": Unknown
            847..863 "explicit_unknown": def explicit_unknown() -> Unknown
            847..865 "explicit_unknown()": Unknown
            866..869 "r11": int
            872..873 "f": def lambda(x: int) -> int
            874..875 "2": Literal[2]
            872..876 "f(2)": int
        "#]],
    );
}

#[test]
fn test_infer_func_param_types_and_kwargs_forwarding() {
    let code = r#"
COPTS = ["-Wall"]
TAGS = ["no_asan"]

def _impl(ctx):
    pass

base_bin = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.label_list(),
        "deps": attr.label_list(),
        "copts": attr.string_list(),
        "linkopts": attr.string_list(),
        "additional_linker_inputs": attr.label_list(),
    },
)

def bin_wrapper(**kwargs):
    base_bin(**kwargs)

def kernel_cc_binary(
        name,
        linker_script,
        srcs = [],
        deps = [],
        copts = [],
        linkopts = [],
        tags = [],
        visibility = None,
        **kwargs):
    """Defines a freestanding kernel binary."""
    elf_name = name + "_elf"
    bin_wrapper(
        name = elf_name,
        srcs = srcs,
        additional_linker_inputs = [linker_script],
        copts = COPTS + copts,
        deps = deps,
        linkopts = ["-T", "$(location %s)" % linker_script] + linkopts,
        tags = TAGS + tags,
        visibility = visibility,
        **kwargs
    )

def with_defaults(a = 0, b = "", c = False, d = [], e = ["x"], f = None, g = None):
    if g == None:
        g = []
    return g

def with_ops(s, xs, d, fmt_arg, or_list):
    s.startswith("a")
    xs.append("b")
    d.items()
    _ = "%d" % fmt_arg
    or_list = or_list or []
    return or_list

def with_stardoc(alpha, beta, gamma):
    """
    Args:
        alpha (str): Name string.
        beta (list[int], optional): Numbers.
        gamma (default: []): Ignored prose.
    """
    pass

kernel_cc_binary
with_defaults
with_ops
with_stardoc
"#;
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec!["label_list", "string_list"],
    ));
    builder.add_global("attr", "attr");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code.to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:?}"
    );
    let module = sema.parse(file).tree(&db);
    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(
        find_fn("kernel_cc_binary").ty(&db).display(&db).to_string(),
        "def kernel_cc_binary(name: string, linker_script: Label, srcs: list[Label] = [], deps: list[Label] = [], copts: list[string] = [], linkopts: list[string] = [], tags: list[string] = [], visibility: list[Label] | None = None, **kwargs) -> None"
    );
    assert_eq!(
        find_fn("with_defaults").ty(&db).display(&db).to_string(),
        "def with_defaults(a: int = 0, b: string = \"\", c: bool = False, d: list[Unknown] = [], e: list[string] = [\"x\"], f = None, g: list[Unknown] | None = None) -> list[Unknown]"
    );
    assert_eq!(
        find_fn("with_ops").ty(&db).display(&db).to_string(),
        "def with_ops(s: string, xs: list[string], d: dict[Unknown, Unknown], fmt_arg: int, or_list: list[Unknown]) -> list[Unknown]"
    );
    assert_eq!(
        find_fn("with_stardoc").ty(&db).display(&db).to_string(),
        "def with_stardoc(alpha: string, beta: list[int], gamma) -> None"
    );
}

#[test]
fn test_format_function_in_diagnostic_no_deadlock() {
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        "def foo(x = 1):\n    return x\n\ny = [foo] + 1\n".to_string(),
    );
    let diags = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(!diags.is_empty());
}

#[test]
fn test_rules_cc_dict_union_large_dict_and_compound_arg_propagation() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_function("struct");
    builder.add_function("dict");
    builder.add_function("list");
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec!["label_list", "string_list", "bool", "string", "label"],
    ));
    builder.add_global("attr", "attr");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();

    let code = r#"
def _impl(ctx):
    pass

def _get_empty_attrs():
    return {}

def _get_extra_attr():
    return attr.label()

common_attrs = {
    "srcs": attr.label_list(),
    "copts": attr.string_list(),
    "k01": attr.bool(),
    "k02": attr.bool(),
    "k03": attr.bool(),
    "k04": attr.bool(),
    "k05": attr.bool(),
    "k06": attr.bool(),
    "k07": attr.bool(),
    "k08": attr.bool(),
    "k09": attr.bool(),
    "k10": attr.bool(),
    "k11": attr.bool(),
    "k12": attr.bool(),
    "k13": attr.bool(),
    "k14": attr.bool(),
    "k15": attr.bool(),
    "k16": attr.bool(),
    "k17": attr.bool(),
    "k18": attr.bool(),
    "k19": attr.bool(),
    "k20": attr.bool(),
    "k21": attr.bool(),
    "k22": attr.bool(),
    "k23": attr.bool(),
    "k24": attr.bool(),
    "k25": attr.bool(),
    "k26": attr.bool(),
    "k27": attr.bool(),
    "k28": attr.bool(),
    "k29": attr.bool(),
    "k30": attr.bool(),
    "k31": attr.bool(),
    "k32": attr.bool(),
    "k33": attr.bool(),
}

semantics = struct(
    get_empty = _get_empty_attrs,
    get_extra = _get_extra_attr,
)

cc_library = rule(
    implementation = _impl,
    attrs = common_attrs | {
        "hdrs": attr.label_list(),
        "deps": attr.label_list(),
        "extra": semantics.get_extra(),
        "licenses": attr.string_list() if True else attr.string(),
    } | semantics.get_empty(),
)

cc_dict_rule = rule(
    implementation = _impl,
    attrs = dict(common_attrs, deps = attr.label_list()),
)

def kernel_cc_library(
        name,
        srcs = [],
        hdrs = [],
        copts = [],
        deps = [],
        tags = [],
        features = [],
        **kwargs):
    cc_library(
        name = name,
        srcs = srcs,
        hdrs = hdrs,
        copts = copts,
        deps = deps,
        tags = tags,
        features = ["dbg"] + features,
        **kwargs
    )

def compound_and_alias(srcs = None, copts = [], deps = [], extra_srcs = [], cond = False, unknown_base = None):
    local_srcs = srcs or []
    cc_dict_rule(
        name = "t",
        srcs = local_srcs,
        copts = unknown_base + copts,
        deps = list(deps),
    )
    cc_library(
        name = "t2",
        srcs = extra_srcs if cond else [],
    )
"#;

    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code.to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(
        find_fn("kernel_cc_library")
            .ty(&db)
            .display(&db)
            .to_string(),
        "def kernel_cc_library(name: string, srcs: list[Label] = [], hdrs: list[Label] = [], copts: list[string] = [], deps: list[Label] = [], tags: list[string] = [], features: list[string] = [], **kwargs) -> None"
    );
    assert_eq!(
        find_fn("compound_and_alias")
            .ty(&db)
            .display(&db)
            .to_string(),
        "def compound_and_alias(srcs: list[Label] | None = None, copts: list[string] = [], deps: list[Label] = [], extra_srcs: list[Label] = [], cond: bool = False, unknown_base: list[string] | None = None) -> None"
    );
}

#[test]
fn test_bidirectional_param_and_ctx_inference() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_type(FixtureType::new("File", vec![], vec![]));
    builder.add_type(FixtureType::new("Target", vec![], vec![]));
    builder.add_type(FixtureType::new(
        "ctx",
        vec![("attr", "struct"), ("actions", "struct")],
        vec![],
    ));
    builder.add_type(FixtureType::new("transition", vec![], vec![]));
    builder.add_function("transition");
    builder.add_type(FixtureType::new("attr", vec![], vec!["label_list", "int"]));
    builder.add_global("attr", "attr");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();

    let code = r#"
def _helper(ctx, out):
    ctx.actions
    return ctx.attr.size_mb

def _impl(ctx):
    out = ctx.attr.name
    return _helper(ctx, out)

my_rule = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.label_list(),
        "size_mb": attr.int(),
    },
)

def make_action(ctx):
    return ctx.actions

def inner_wins(srcs = []):
    my_rule(name = "a", srcs = srcs)

inner_wins(["a.c"])

def outer_fills(x, y):
    return x

outer_fills("hi", 42)

def outer_refines(xs = []):
    return xs

outer_refines([1, 2])

def kw_only(*, flag):
    return flag

kw_only(123)
"#;

    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code.to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(
        find_fn("_helper").ty(&db).display(&db).to_string(),
        "def _helper(ctx: ctx, out: string) -> int"
    );
    assert_eq!(
        find_fn("_impl").ty(&db).display(&db).to_string(),
        "def _impl(ctx: ctx) -> int"
    );
    assert_eq!(
        find_fn("make_action").ty(&db).display(&db).to_string(),
        "def make_action(ctx: ctx) -> struct"
    );
    assert_eq!(
        find_fn("inner_wins").ty(&db).display(&db).to_string(),
        "def inner_wins(srcs: list[Label] = []) -> None"
    );
    assert_eq!(
        find_fn("outer_fills").ty(&db).display(&db).to_string(),
        "def outer_fills(x: string, y: int) -> string"
    );
    assert_eq!(
        find_fn("outer_refines").ty(&db).display(&db).to_string(),
        "def outer_refines(xs: list[int] = []) -> list[int]"
    );
    assert_eq!(
        find_fn("kw_only").ty(&db).display(&db).to_string(),
        "def kw_only(*, flag) -> Unknown"
    );
}

#[test]
fn test_depset_generics_and_empty_containers() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_function("depset");
    builder.add_function("DefaultInfo");
    builder.add_type(FixtureType::new("File", vec![("path", "string")], vec![]));
    builder.add_type(FixtureType::new("Target", vec![], vec![]));
    builder.add_type(FixtureType::new("depset", vec![], vec!["to_list"]));
    builder.add_type(FixtureType::new(
        "DefaultInfo",
        vec![("files", "depset")],
        vec![],
    ));
    builder.add_type(FixtureType::new("actions", vec![], vec!["declare_file"]));
    builder.add_type(FixtureType::new(
        "ctx",
        vec![("attr", "struct"), ("actions", "actions")],
        vec![],
    ));
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec!["label_keyed_string_dict"],
    ));
    builder.add_global("attr", "attr");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();

    let code = r#"
d_empty = depset()
d_str = depset(["a", "b"])
d_trans = depset(direct = ["c"], transitive = [d_str])
l_str = d_trans.to_list()
d_annot = depset(["x"]) # type: depset[string]
d_bad = depset([1]) # type: depset[string]

def _impl(ctx):
    out = ctx.attr.name
    inputs = []
    for target, dest_path in ctx.attr.files.items():
        t_files = target.files
        target_files = t_files.to_list()
        src = target_files[0]
        inputs.append(src)
    d_out = depset(target_files)
    info = DefaultInfo(files = d_out)
    info_files = info.files
    return [info]

my_rule = rule(
    implementation = _impl,
    attrs = {
        "files": attr.label_keyed_string_dict(),
    },
)

def unwrap_depset(d):
    return d.to_list()

unwrap_depset(depset([1, 2]))

def mut_examples():
    xs = []
    xs.extend([1, 2])
    ys = []
    ys += ["a"]
    d = {}
    d["k"] = 1
    cyc = []
    cyc.append(cyc[0])
    return xs
"#;

    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code.to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);

    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found"))
    };

    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(find_var_ty("d_empty"), "depset[Unknown]");
    assert_eq!(find_var_ty("d_str"), "depset[string]");
    assert_eq!(find_var_ty("d_trans"), "depset[string]");
    assert_eq!(find_var_ty("l_str"), "list[string]");
    assert_eq!(find_var_ty("d_annot"), "depset[string]");
    assert_eq!(find_var_ty("d_bad"), "depset[string]");
    assert_eq!(find_var_ty("t_files"), "depset[File]");
    assert_eq!(find_var_ty("target_files"), "list[File]");
    assert_eq!(find_var_ty("src"), "File");
    assert_eq!(find_var_ty("inputs"), "list[File]");
    assert_eq!(find_var_ty("d_out"), "depset[File]");
    assert_eq!(find_var_ty("info_files"), "depset[File]");

    assert_eq!(
        find_fn("unwrap_depset").ty(&db).display(&db).to_string(),
        "def unwrap_depset(d: depset[int]) -> list[int]"
    );
    assert_eq!(find_var_ty("xs"), "list[int]");
    assert_eq!(find_var_ty("ys"), "list[string]");
    assert_eq!(find_var_ty("d"), "dict[string, int]");
    assert_eq!(find_var_ty("cyc"), "list[Unknown]");

    let diags: Vec<_> = db
        .gcx()
        .with_tcx(&db, |tcx| tcx.diagnostics_for_file(file))
        .into_iter()
        .map(|d| d.message)
        .collect();
    assert!(
        diags
            .iter()
            .any(|m| m.contains("depset[int]") && m.contains("depset[string]")),
        "expected depset assignability error, got: {diags:?}"
    );
}

#[test]
fn test_upstream_pr_and_issue_fixes() {
    // 1. PR #444 / Issue #441: union return type comments & Optional[T]
    check_infer(
        r#"
def baz():
    # type: () -> string | int | None
    pass

def opt():
    # type: () -> Optional[string]
    pass

a = baz()
b = opt()
"#,
        expect![[r#"
            116..117 "a": string | int | None
            120..123 "baz": def baz() -> string | int | None
            120..125 "baz()": string | int | None
            126..127 "b": string | None
            130..133 "opt": def opt() -> string | None
            130..135 "opt()": string | None
        "#]],
    );

    // 2. PR #438 / Issue #257: bare `*` marker in function type comments
    check_infer(
        r#"
def bazel_env(*, name, tools = {}, **kwargs):
    # type: (string, dict[string, string], **string) -> None
    pass

bazel_env(name = "ok", tools = {"a": "b"})
bazel_env(name = {})
"#,
        expect![[r#"
            32..34 "{}": dict[Unknown, Unknown]
            118..127 "bazel_env": def bazel_env(*, name: string, tools: dict[string, string] = {}, **kwargs: string) -> None
            135..139 "\"ok\"": Literal["ok"]
            150..153 "\"a\"": Literal["a"]
            155..158 "\"b\"": Literal["b"]
            149..159 "{\"a\": \"b\"}": dict[string, string]
            118..160 "bazel_env(name = \"ok\", tools = {\"a\": \"b\"})": None
            161..170 "bazel_env": def bazel_env(*, name: string, tools: dict[string, string] = {}, **kwargs: string) -> None
            178..180 "{}": dict[Unknown, Unknown]
            161..181 "bazel_env(name = {})": None

            178..180 Argument of type "dict[Unknown, Unknown]" cannot be assigned to parameter of type "string"
        "#]],
    );

    // 3. PR #440 / Issue #439: loop iterable referencing loop variable name
    check_infer(
        r#"
def f():
    for x in [1, 2]:
        for x in [x]:
            x
"#,
        expect![[r#"
            18..19 "x": int
            24..25 "1": Literal[1]
            27..28 "2": Literal[2]
            23..29 "[1, 2]": list[int]
            43..44 "x": int
            49..50 "x": int
            48..51 "[x]": list[int]
            65..66 "x": int
        "#]],
    );
    check_infer(
        r#"
for x in x:
    x
"#,
        expect![[r#"
            5..6 "x": Unknown
            10..11 "x": Unbound
            17..18 "x": Unknown

            10..11 "x" is not defined
        "#]],
    );

    // 4. PR #423: `print(..., sep = ...)`
    check_infer(
        r#"print("a", sep = ",")"#,
        expect![[r#"
            0..5 "print": def print(*args: Any, sep: string = None) -> None
            6..9 "\"a\"": Literal["a"]
            17..20 "\",\"": Literal[","]
            0..21 "print(\"a\", sep = \",\")": None
        "#]],
    );

    // 5. Issue #386: empty container in `if` expr and list `+`
    check_infer(
        r#"
def f(cond):
    args = ["foo"] + (["--bar"] if cond else [])
    d = {"a": 1} if cond else {}
    return args
"#,
        expect![[r#"
            18..22 "args": list[string]
            26..31 "\"foo\"": Literal["foo"]
            25..32 "[\"foo\"]": list[string]
            37..44 "\"--bar\"": Literal["--bar"]
            36..45 "[\"--bar\"]": list[string]
            49..53 "cond": Unknown
            59..61 "[]": list[Unknown]
            36..61 "[\"--bar\"] if cond else []": list[string]
            35..62 "([\"--bar\"] if cond else [])": list[string]
            25..62 "[\"foo\"] + ([\"--bar\"] if cond else [])": list[string]
            67..68 "d": dict[string, int]
            72..75 "\"a\"": Literal["a"]
            77..78 "1": Literal[1]
            71..79 "{\"a\": 1}": dict[string, int]
            83..87 "cond": Unknown
            93..95 "{}": dict[Unknown, Unknown]
            71..95 "{\"a\": 1} if cond else {}": dict[string, int]
            107..111 "args": list[string]
        "#]],
    );

    // 6. Issue #171: union binary ops
    check_infer(
        r#"
def f(x, y):
    # type: (Any | Unknown, int | float) -> None
    s = "prefix_" + x
    n = y + 1
"#,
        expect![[r#"
            67..68 "s": Unknown
            71..80 "\"prefix_\"": Literal["prefix_"]
            83..84 "x": Any | Unknown
            71..84 "\"prefix_\" + x": Unknown
            89..90 "n": int | float
            93..94 "y": int | float
            97..98 "1": Literal[1]
            93..98 "y + 1": int | float
        "#]],
    );

    // 7. Issue #406: calling a union of callables
    check_infer(
        r#"
def func1():
    return 1

def func2():
    return "a"

def f(cond):
    my_func = func1 if cond else func2
    res = my_func()
"#,
        expect![[r#"
            25..26 "1": Literal[1]
            52..55 "\"a\"": Literal["a"]
            74..81 "my_func": def func1() -> int | def func2() -> string
            84..89 "func1": def func1() -> int
            93..97 "cond": Unknown
            103..108 "func2": def func2() -> string
            84..108 "func1 if cond else func2": def func1() -> int | def func2() -> string
            113..116 "res": int | string
            119..126 "my_func": def func1() -> int | def func2() -> string
            119..128 "my_func()": int | string
        "#]],
    );

    // 8. Issues #405 & #367: variable read before reassignment inside a loop
    check_infer_with_unused_definitions(
        r#"
def foo():
    found = False
    for i in range(10):
        if found:
            break
        if i == 5:
            found = True
    return ""
"#,
        expect![[r#"
            16..21 "found": Literal[False]
            24..29 "False": Literal[False]
            38..39 "i": int
            43..48 "range": def range(x0: int, x1: int = None, x2: int = None) -> range
            49..51 "10": Literal[10]
            43..52 "range(10)": range
            65..70 "found": bool
            101..102 "i": int
            106..107 "5": Literal[5]
            101..107 "i == 5": bool
            121..126 "found": Literal[True]
            129..133 "True": Literal[True]
            145..147 "\"\"": Literal[""]
        "#]],
    );

    // 9. Issue #417: struct field inference through function return
    check_infer(
        r#"
def make_s():
    return struct(field1 = 1, field2 = "hi")

s = make_s()
f1 = s.field1
"#,
        expect![[r#"
            26..32 "struct": def struct(*args, **kwargs) -> Unknown
            42..43 "1": Literal[1]
            54..58 "\"hi\"": Literal["hi"]
            26..59 "struct(field1 = 1, field2 = \"hi\")": struct
            61..62 "s": struct
            65..71 "make_s": def make_s() -> struct
            65..73 "make_s()": struct
            74..76 "f1": Literal[1]
            79..80 "s": struct
            79..87 "s.field1": Literal[1]
        "#]],
    );

    // 10. PR #425 & #428/#419: `flag_alias` and `bazel_dep(repo_name = None)`
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Module,
            is_external: false,
        },
        r#"
flag_alias(name = "foo", starlark_flag = "//defs:foo")
bazel_dep(name = "rules_cc", version = "0.1.0", repo_name = None)
"#
        .to_string(),
    );
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    // 11. Issues #388 & #102: `macro(inherit_attrs = ...)` and `callable` protocol
    let mut db = TestDatabaseBuilder::default();
    db.add_function("rule");
    db.add_function("macro");
    let db = db.build();
    let rule_ty = TyKind::Rule(crate::typeck::Rule {
        kind: crate::typeck::RuleKind::Build,
        doc: None,
        attrs: None,
    })
    .intern();
    let (callable_ty, errs) = crate::typeck::resolve_builtin_type_ref(
        &db,
        &crate::typeck::TypeRef::from_str_opt("callable"),
    );
    assert!(errs.is_empty());
    assert!(assign_tys(&db, &rule_ty, &callable_ty));
    let (rule_ref_ty, errs) =
        crate::typeck::resolve_builtin_type_ref(&db, &crate::typeck::TypeRef::from_str_opt("rule"));
    assert!(errs.is_empty());
    assert!(assign_tys(&db, &rule_ty, &rule_ref_ty));
}

#[test]
fn test_native_type_annotations() {
    let mut db = TestDatabaseBuilder::default();
    db.add_function("str");
    let mut db = db.build();
    let src = r#"
def f(x: int, y: list[string] = [], *args: int, **kwargs: Any) -> bool | None:
    if x > 0:
        return True
    return None

z: dict[string, int] = {"a": 1}
w: str = "hi"
u = None  # type: Union[string, None]
r = f(1)
"#;
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        src.to_string(),
    );
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut parse_errors = Vec::new();
    pesto_syntax::parse_module(src, &mut |err| parse_errors.push(err));
    assert!(parse_errors.is_empty(), "{parse_errors:#?}");

    let sema = crate::Semantics::new(&db);
    let parse = sema.parse(file);
    let root = parse.syntax(&db);
    let r_ty = root
        .descendants()
        .filter_map(pesto_syntax::ast::AssignStmt::cast)
        .find(|s| s.lhs().is_some_and(|l| l.syntax().text() == "r"))
        .and_then(|s| sema.type_of_expr(file, &s.lhs()?))
        .unwrap();
    assert_eq!(r_ty.display(&db).to_string(), "bool | None");
}

#[test]
fn test_return_type_checking() {
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def bad() -> int:
    return "oops"

def good(flag: bool) -> int | None:
    if flag:
        return 1
    return None

def outer() -> int:
    def inner() -> string:
        return "ok"
    _ = inner()
    return 42
"#
        .to_string(),
    );
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    let ret_errors: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.message.contains("not assignable to declared return type"))
        .collect();
    assert_eq!(ret_errors.len(), 1, "{diagnostics:#?}");
    assert!(ret_errors[0].message.contains("Literal[\"oops\"]"));
    assert!(ret_errors[0].message.contains("\"int\""));
}

#[test]
fn test_type_guards_none_truthiness_and_early_exit() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("fail");
    builder.add_function("type");
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def none_branches(x):
    # type: (int | None) -> int
    if x != None:
        pos = x
        return pos
    else:
        neg = x
        return 0

def truthiness(x):
    # type: (string | None) -> string
    if x:
        truthy = x
        return truthy
    if not x:
        return ""
    return x

def early_return(x):
    # type: (int | None) -> int
    if x == None:
        return 0
    after_ret = x
    return after_ret + 1

def early_fail(x):
    # type: (int | None) -> int
    if x == None:
        fail("missing")
    after_fail = x
    return after_fail + 1

def reassign_none(x):
    # type: (string | None) -> string
    if x == None:
        x = "default"
    merged = x
    return merged

def or_fallback(opt_str, opt_none):
    # type: (string | None, string | None) -> None
    with_default = opt_str or "default"
    still_opt = opt_none or None
    _ = (with_default, still_opt)
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found"))
    };

    assert_eq!(find_var_ty("pos"), "int");
    assert_eq!(find_var_ty("neg"), "None");
    assert_eq!(find_var_ty("truthy"), "string");
    assert_eq!(find_var_ty("after_ret"), "int");
    assert_eq!(find_var_ty("after_fail"), "int");
    assert_eq!(find_var_ty("merged"), "string");
    assert_eq!(find_var_ty("with_default"), "string");
    assert_eq!(find_var_ty("still_opt"), "string | None");
}

#[test]
fn test_type_guards_type_call_compound_ternary_comp_and_loop() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("type");
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def exhaustive(x):
    # type: (int | string | None) -> int
    if type(x) == "string":
        is_str = x
        return 1
    elif type(x) != "int":
        is_none = x
        return 2
    else:
        is_int = x
        return is_int

def type_in_and_unknown(x, u):
    # type: (list[int] | tuple[string, ...] | int, Unknown) -> None
    if type(x) in ("list", "tuple"):
        seq = x
        _ = seq
    if type(u) == "string":
        narrowed_u = u
        _ = narrowed_u

def compound(x):
    # type: (int | string | None) -> None
    if x != None and type(x) == "string":
        and_str = x
        _ = and_str
    if not (x == None or type(x) == "int"):
        demorgan_str = x
        _ = demorgan_str

def ternary_and_comp(x, xs):
    # type: (string | None, list[int | None]) -> None
    t = (x if x != None else "")
    _ = t
    ys = [v + 1 for v in xs if v != None]
    _ = ys
    for item in xs:
        if item != None:
            loop_item = item
            _ = loop_item
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found"))
    };

    assert_eq!(find_var_ty("is_str"), "string");
    assert_eq!(find_var_ty("is_none"), "None");
    assert_eq!(find_var_ty("is_int"), "int");
    assert_eq!(find_var_ty("seq"), "list[int] | tuple[string, ...]");
    assert_eq!(find_var_ty("narrowed_u"), "string");
    assert_eq!(find_var_ty("and_str"), "string");
    assert_eq!(find_var_ty("demorgan_str"), "string");
    assert_eq!(find_var_ty("t"), "string");
    assert_eq!(find_var_ty("ys"), "list[int]");
    assert_eq!(find_var_ty("loop_item"), "int");
}

#[test]
fn test_dynamic_providers_and_indexable_builtins() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_type(FixtureType::new("File", vec![], vec![]));
    builder.add_type(FixtureType::new("Label", vec![], vec![]));
    builder.add_type(FixtureType::new("OutputGroupInfo", vec![], vec![]));
    builder.add_type(FixtureType::new("ToolchainInfo", vec![], vec![]));
    builder.add_type(FixtureType::new("ExecGroupContext", vec![], vec![]));
    builder.add_type(FixtureType::new("ToolchainContext", vec![], vec![]));
    builder.add_type(FixtureType::new("ExecGroupCollection", vec![], vec![]));
    builder.add_global("OutputGroupInfo", "OutputGroupInfo");
    builder.add_global("ToolchainInfo", "ToolchainInfo");
    builder.add_function("Label");
    let mut db = builder.build();

    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def check_builtins(t, toolchains, exec_groups):
    # type: (Target, ToolchainContext, ExecGroupCollection) -> None
    og = t[OutputGroupInfo].my_group
    has_tc = "//a:b" in toolchains
    tc_str = toolchains["//a:b"]
    tc_lbl = toolchains[Label("//a:b")]
    custom = tc_str.custom_field
    has_eg = "foo" in exec_groups
    eg = exec_groups["foo"]
    made_tc = ToolchainInfo(compiler = "gcc")
    _ = (og, has_tc, tc_str, tc_lbl, custom, has_eg, eg, made_tc)
"#
        .to_string(),
    );
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(
        diagnostics.is_empty(),
        "unexpected false-positive diagnostics: {diagnostics:#?}"
    );

    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found"))
    };
    assert_eq!(find_var_ty("og"), "depset[File]");
    assert_eq!(find_var_ty("tc_str"), "ToolchainInfo | None");
    assert_eq!(find_var_ty("tc_lbl"), "ToolchainInfo | None");
    assert_eq!(find_var_ty("eg"), "ExecGroupContext");
    assert_eq!(find_var_ty("has_tc"), "bool");
    assert_eq!(find_var_ty("has_eg"), "bool");
}

#[test]
fn test_kwargs_body_inference() {
    let mut builder = TestDatabaseBuilder::default();
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def assign_keys(**kwargs):
    kwargs["a"] = 1
    kwargs["b"] = 2
    val_a = kwargs["a"]
    return val_a

def dict_defaults(**kwargs):
    t = kwargs.get("timeout", 30)
    f = kwargs.pop("flag", False)
    tags = kwargs.setdefault("tags", ["a"])
    return (t, f, tags)

def binop_key(**kwargs):
    x = kwargs["x"] + 1
    return x

def iter_values(**kwargs):
    total = 0
    for v in kwargs.values():
        total += v
    return total

def take_int_dict(d):
    # type: (dict[string, int]) -> None
    pass

def forwarded_to_typed(**kwargs):
    take_int_dict(kwargs)

def stardoc_kwargs(**kwargs):
    """
    Args:
        **kwargs (dict[str, int]): Integer options.
    """
    pass
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("function `{name}` not found"))
    };
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found"))
    };

    assert_eq!(
        find_fn("assign_keys").ty(&db).display(&db).to_string(),
        "def assign_keys(**kwargs: int) -> int"
    );
    assert_eq!(find_var_ty("val_a"), "int");
    assert_eq!(find_var_ty("t"), "int");
    assert_eq!(find_var_ty("f"), "bool");
    assert_eq!(find_var_ty("tags"), "list[string]");
    assert_eq!(find_var_ty("x"), "int");
    assert_eq!(
        find_fn("iter_values").ty(&db).display(&db).to_string(),
        "def iter_values(**kwargs: int) -> int"
    );
    assert_eq!(
        find_fn("forwarded_to_typed")
            .ty(&db)
            .display(&db)
            .to_string(),
        "def forwarded_to_typed(**kwargs: int) -> None"
    );
    assert_eq!(
        find_fn("stardoc_kwargs").ty(&db).display(&db).to_string(),
        "def stardoc_kwargs(**kwargs: int) -> None"
    );
}

#[test]
fn test_kwargs_caller_and_unpack_inference() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("struct");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def homo(**kwargs):
    return kwargs

homo(a = 1, b = 2)

def mixed(**kwargs):
    return kwargs

mixed(a = 1, b = "x")

def unpack_caller(**kwargs):
    return kwargs

d_int = {"k": 10}
unpack_caller(**d_int)

def make_dict(**kwargs):
    return dict(**kwargs)

make_dict(a = 1, b = 2)

cfg = {"host": "localhost", "port": 8080}
s = struct(a = 1, **cfg)
s_host = s.host
s_port = s.port
s_a = s.a
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap()
    };
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(
        find_fn("homo").ty(&db).display(&db).to_string(),
        "def homo(**kwargs: int) -> dict[string, int]"
    );
    assert_eq!(
        find_fn("mixed").ty(&db).display(&db).to_string(),
        "def mixed(**kwargs: int | string) -> dict[string, int | string]"
    );
    assert_eq!(
        find_fn("unpack_caller").ty(&db).display(&db).to_string(),
        "def unpack_caller(**kwargs: int) -> dict[string, int]"
    );
    assert_eq!(
        find_fn("make_dict").ty(&db).display(&db).to_string(),
        "def make_dict(**kwargs: int) -> dict[string, int]"
    );
    assert_eq!(find_var_ty("s_host"), "Literal[\"localhost\"]");
    assert_eq!(find_var_ty("s_port"), "Literal[8080]");
    assert_eq!(find_var_ty("s_a"), "Literal[1]");
}

#[test]
fn test_kwargs_forwarding_and_dict_methods() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec!["label_list", "string"],
    ));
    builder.add_global("attr", "attr");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def _impl(ctx):
    pass

my_rule = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.label_list(),
        "greeting": attr.string(),
    },
)

def wrap(name, **kwargs):
    s_idx = kwargs["srcs"]
    s_get = kwargs.get("srcs")
    s_pop = kwargs.pop("srcs", [])
    s_copy = dict(kwargs)["srcs"]
    _ = (s_idx, s_get, s_pop, s_copy)
    my_rule(name = name, **kwargs)

def rec_a(**kwargs):
    rec_b(**kwargs)

def rec_b(**kwargs):
    rec_a(**kwargs)
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_fn = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                }
                _ => None,
            })
            .unwrap()
    };
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(find_var_ty("s_idx"), "list[Label]");
    assert_eq!(find_var_ty("s_get"), "list[Label] | None");
    assert_eq!(find_var_ty("s_pop"), "list[Label]");
    assert_eq!(find_var_ty("s_copy"), "list[Label]");
    assert_eq!(
        find_fn("wrap").ty(&db).display(&db).to_string(),
        "def wrap(name: string, **kwargs) -> None"
    );
    // Recursive kwargs forwarding must terminate cleanly.
    assert_eq!(
        find_fn("rec_a").ty(&db).display(&db).to_string(),
        "def rec_a(**kwargs) -> None"
    );
}

#[test]
fn test_kwargs_call_site_diagnostics() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec!["label_list", "string"],
    ));
    builder.add_global("attr", "attr");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def _impl(ctx):
    pass

my_rule = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.label_list(),
        "greeting": attr.string(),
    },
)

def f_int_x(x, **kwargs):
    # type: (int, **Any) -> None
    pass

def f_only_x(x):
    # type: (int) -> None
    pass

def f_int_kw(**kwargs):
    # type: (**int) -> None
    pass

def wrap_direct(name, **kwargs):
    my_rule(name = name, **kwargs)

def wrap_pop(name, **kwargs):
    srcs = kwargs.pop("srcs", None)
    my_rule(name = name, srcs = srcs or [], **kwargs)

def caller():
    extra = {}
    f_int_x(**123)
    f_int_x(**{1: "a"})
    f_int_x(x = "bad", **extra)
    f_only_x(**{"x": "bad"})
    f_only_x(**{"unknown": 1})
    f_int_kw(**{"a": "bad"})
    wrap_direct(name = "t", srcs = 123)
    wrap_pop(name = "t2", srcs = 123)
"#
        .to_string(),
    );
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();

    assert!(
        messages
            .iter()
            .any(|m| m.contains("cannot be unpacked as keyword arguments")),
        "expected non-dict unpack diagnostic, got: {messages:#?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("Unpacked dictionary keys must be of type \"string\"")),
        "expected non-string key diagnostic, got: {messages:#?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("cannot be assigned to parameter of type \"int\"")),
        "expected int mismatch diagnostic, got: {messages:#?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("Unexpected keyword argument \"unknown\"")),
        "expected unexpected kwarg diagnostic, got: {messages:#?}"
    );
    let label_list_errors = messages
        .iter()
        .filter(|m| m.contains("cannot be assigned to parameter of type \"list[Label]\""))
        .count();
    assert_eq!(
        label_list_errors, 1,
        "expected exactly 1 forwarded srcs error (wrap_direct only, not wrap_pop), got: {messages:#?}"
    );
}

#[test]
fn test_list_tuple_dict_pair_constructors() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("select");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
xs = list({"a": 1, "b": 2}.values())
ys = list(range(3))
zs = list()
ts = tuple(["a", "b"])
t_empty = tuple()
t_fixed = tuple((1, "a"))
d_from_items = dict({"a": 1, "b": 2}.items())
d_empty = dict()
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(find_var_ty("xs"), "list[int]");
    assert_eq!(find_var_ty("ys"), "list[int]");
    assert_eq!(find_var_ty("zs"), "list[Unknown]");
    assert_eq!(find_var_ty("ts"), "tuple[string, ...]");
    assert_eq!(find_var_ty("t_empty"), "tuple[]");
    assert_eq!(find_var_ty("t_fixed"), "tuple[Literal[1], Literal[\"a\"]]");
    assert_eq!(find_var_ty("d_from_items"), "dict[string, int]");
    assert_eq!(find_var_ty("d_empty"), "dict[Unknown, Unknown]");
}

#[test]
fn test_type_call_narrowing_and_aug_add_and_stardoc_refinement() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("fail");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        r#"
def narrow_tuple(key):
    if type(key) == type(()):
        in_tuple = key
        return in_tuple
    else:
        in_other = key
        return in_other

_ = narrow_tuple(("a", "b"))
_ = narrow_tuple("c")

def accumulate(items):
    out = list(items)
    out += ["extra"]
    return out

_ = accumulate(["a", "b"])

def take_list(xs):
    """Takes a list.

    Args:
        xs (list): Items to process.
    """
    return xs

_ = take_list(["x"])
"#
        .to_string(),
    );
    let sema = crate::Semantics::new(&db);
    let module = sema.parse(file).tree(&db);
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap()
    };
    let find_fn_ty = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(file, def)
                        .map(|c| c.ty(&db).display(&db).to_string())
                }
                _ => None,
            })
            .unwrap()
    };

    assert_eq!(find_var_ty("in_tuple"), "tuple[string, string]");
    assert_eq!(find_var_ty("in_other"), "string");
    assert_eq!(find_var_ty("out"), "list[string]");
    assert_eq!(
        find_fn_ty("accumulate"),
        "def accumulate(items: list[string]) -> list[string]"
    );
    assert_eq!(
        find_fn_ty("take_list"),
        "def take_list(xs: list[string]) -> list[string]"
    );
}

#[test]
fn test_rules_rust_all_crate_deps_type_resolution() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("select");
    builder.add_function("struct");
    builder.add_function("fail");
    builder.add_function("Label");
    builder.add_type(FixtureType::new("Label", vec![], vec![]));
    builder.add_type(FixtureType::new("native", vec![], vec!["package_name"]));
    builder.add_global("native", "native");
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        ..Default::default()
    });
    let mut db = builder.build();

    let selects_src = r#"
def _with_or(input_dict, no_match_error = ""):
    return select(_with_or_dict(input_dict), no_match_error = no_match_error)

def _with_or_dict(input_dict):
    output_dict = {}
    for (key, value) in input_dict.items():
        if type(key) == type(()):
            for config_setting in key:
                if config_setting in output_dict.keys():
                    fail("key %s appears multiple times" % config_setting)
                output_dict[config_setting] = value
        else:
            if key in output_dict.keys():
                fail("key %s appears multiple times" % key)
            output_dict[key] = value
    return output_dict

selects = struct(
    with_or = _with_or,
    with_or_dict = _with_or_dict,
)
"#;

    let mut conditions = String::from("_CONDITIONS = {\n");
    for i in 0..40 {
        if i % 5 == 0 {
            let _ = writeln!(conditions, "    \"empty-{i}\": [],");
        } else {
            let _ = writeln!(
                conditions,
                "    \"target-{i}\": [\"@rules_rust//rust/platform:target-{i}\"],"
            );
        }
    }
    conditions.push_str("}\n");

    let crates_src = format!(
        r#"
load("@bazel_skylib//lib:selects.bzl", "selects")

_COMMON_CONDITION = ""

def _flatten_dependency_maps(all_dependency_maps):
    """Flatten a list of dependency maps into one dictionary.

    Args:
        all_dependency_maps (list): A list of dicts as described above

    Returns:
        dict: A dictionary as described above
    """
    dependencies = {{}}

    for workspace_deps_map in all_dependency_maps:
        for pkg_name, conditional_deps_map in workspace_deps_map.items():
            if pkg_name not in dependencies:
                non_frozen_map = dict()
                for key, values in conditional_deps_map.items():
                    non_frozen_map.update({{key: dict(values.items())}})
                dependencies.setdefault(pkg_name, non_frozen_map)
                continue

            for condition, deps_map in conditional_deps_map.items():
                if condition not in dependencies[pkg_name]:
                    dependencies[pkg_name].setdefault(condition, dict(deps_map.items()))
                    continue

                for crate_name, crate_label in deps_map.items():
                    dependencies[pkg_name][condition].update({{crate_name: crate_label}})

    return dependencies

def all_crate_deps(
        normal = False,
        normal_dev = False,
        proc_macro = False,
        package_name = None):
    if package_name == None:
        package_name = native.package_name()
    pkg_after = package_name

    all_dependency_maps = []
    if normal:
        all_dependency_maps.append(_NORMAL_DEPENDENCIES)
    if normal_dev:
        all_dependency_maps.append(_NORMAL_DEV_DEPENDENCIES)
    if proc_macro:
        all_dependency_maps.append(_PROC_MACRO_DEPENDENCIES)

    if not all_dependency_maps:
        all_dependency_maps.append(_NORMAL_DEPENDENCIES)

    dependencies = _flatten_dependency_maps(all_dependency_maps).pop(pkg_after, None)

    if not dependencies:
        if dependencies == None:
            fail("Tried to get all_crate_deps for package " + pkg_after)
        else:
            return []

    deps_after = dependencies
    crate_deps = list(deps_after.pop(_COMMON_CONDITION, {{}}).values())
    for condition, deps in deps_after.items():
        cond_var = condition
        deps_var = deps
        cond_tuple = tuple(_CONDITIONS[cond_var])
        selected = selects.with_or({{
            cond_tuple: deps_var.values(),
            "//conditions:default": [],
        }})
        crate_deps += selected

    return crate_deps

def aliases(
        normal = False,
        package_name = None):
    if package_name == None:
        package_name = native.package_name()
    all_aliases_maps = []
    if normal:
        all_aliases_maps.append(_NORMAL_ALIASES)
    if not all_aliases_maps:
        all_aliases_maps.append(_NORMAL_ALIASES)
    res = _flatten_dependency_maps(all_aliases_maps).pop(package_name, None)
    if not res:
        return dict()
    common_items = res.pop(_COMMON_CONDITION, {{}}).items()
    return dict(common_items)

_NORMAL_DEPENDENCIES = {{
    "pkg_a": {{
        _COMMON_CONDITION: {{
            "anyhow": Label("@crates//anyhow-1.0.0"),
        }},
    }},
    "pkg_empty": {{
    }},
}}

_NORMAL_DEV_DEPENDENCIES = {{
    "pkg_empty": {{
    }},
    "pkg_a": {{
        _COMMON_CONDITION: {{
            "expect-test": Label("@crates//expect-test-1.5.1"),
        }},
    }},
}}

_PROC_MACRO_DEPENDENCIES = {{
    "pkg_a": {{
    }},
    "pkg_empty": {{
    }},
}}

_NORMAL_ALIASES = {{
    "pkg_a": {{
        _COMMON_CONDITION: {{
            Label("@crates//salsa-2022-0.1.0"): "salsa",
        }},
    }},
    "pkg_empty": {{
    }},
}}

{conditions}
"#
    );

    db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: true,
        },
        selects_src.to_string(),
    );
    db.register_load("@bazel_skylib//lib:selects.bzl", FileId(0));
    let crates_file = db.create_file(
        FileId(1),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: true,
        },
        crates_src,
    );

    let sema = crate::Semantics::new(&db);
    let module = sema.parse(crates_file).tree(&db);
    let find_var_ty = |name: &str| {
        module
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(crates_file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found"))
    };
    let find_fn_ret_ty = |name: &str| {
        module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == name) =>
                {
                    sema.callable_for_def(crates_file, def)
                        .map(|c| c.ret_ty(&db).display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("function `{name}` not found"))
    };

    let find_var_ty_in = |fn_name: &str, name: &str| {
        let def = module
            .statements()
            .find_map(|stmt| match stmt {
                pesto_syntax::ast::Statement::Def(def)
                    if def
                        .name()
                        .and_then(|n| n.name())
                        .is_some_and(|t| t.text() == fn_name) =>
                {
                    Some(def)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("function `{fn_name}` not found"));
        def.syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|assign| match assign.lhs()? {
                pesto_syntax::ast::Expression::Name(n)
                    if n.name().is_some_and(|t| t.text() == name) =>
                {
                    sema.type_of_expr(crates_file, &pesto_syntax::ast::Expression::Name(n))
                        .map(|t| t.display(&db).to_string())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("variable `{name}` not found in `{fn_name}`"))
    };

    assert_eq!(
        find_var_ty("_NORMAL_DEPENDENCIES"),
        "dict[string, dict[string, dict[string, Label]]]"
    );
    assert_eq!(
        find_var_ty("_NORMAL_DEV_DEPENDENCIES"),
        "dict[string, dict[string, dict[string, Label]]]"
    );
    assert_eq!(
        find_var_ty("_NORMAL_ALIASES"),
        "dict[string, dict[string, dict[Label, string]]]"
    );
    assert_eq!(find_var_ty("_CONDITIONS"), "dict[string, list[string]]");

    assert_eq!(
        find_var_ty_in("all_crate_deps", "all_dependency_maps"),
        "list[dict[string, dict[string, dict[string, Label]]]]"
    );
    assert_eq!(
        find_var_ty_in("all_crate_deps", "dependencies"),
        "dict[string, dict[string, Label]] | None"
    );
    assert_eq!(
        find_var_ty_in("all_crate_deps", "deps_after"),
        "dict[string, dict[string, Label]]"
    );
    assert_eq!(
        find_var_ty_in("all_crate_deps", "crate_deps"),
        "list[Label]"
    );
    assert_eq!(find_var_ty_in("all_crate_deps", "cond_var"), "string");
    assert_eq!(
        find_var_ty_in("all_crate_deps", "deps_var"),
        "dict[string, Label]"
    );
    assert_eq!(
        find_var_ty_in("all_crate_deps", "cond_tuple"),
        "tuple[string, ...]"
    );
    assert_eq!(find_var_ty_in("all_crate_deps", "selected"), "list[Label]");
    assert_eq!(find_fn_ret_ty("all_crate_deps"), "list[Label]");
    assert_eq!(find_fn_ret_ty("aliases"), "dict[Label, string]");

    let flattened_deps_ty = find_var_ty_in("_flatten_dependency_maps", "dependencies");
    assert!(
        !flattened_deps_ty.contains("Unknown") && !flattened_deps_ty.contains("Any"),
        "expected no Unknown/Any in `_flatten_dependency_maps.dependencies`, got: {flattened_deps_ty}"
    );
    assert!(
        flattened_deps_ty.contains("Label") && flattened_deps_ty.contains("string"),
        "expected Label and string in `_flatten_dependency_maps.dependencies`, got: {flattened_deps_ty}"
    );

    let diagnostics = db
        .gcx
        .with_tcx(&db, |tcx| tcx.diagnostics_for_file(crates_file));
    assert!(
        diagnostics.is_empty(),
        "expected zero diagnostics on crates.bzl fixture, got: {diagnostics:#?}"
    );
}

thread_local! {
    static TERMINATION_VISITS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(super) fn record_termination_visit() {
    if let Some(count) = TERMINATION_VISITS.get() {
        // Stop an exponential regression before it stalls the test suite.
        assert!(count < 2_000, "excessive recursive call termination checks");
        TERMINATION_VISITS.set(Some(count + 1));
    }
}

#[test]
fn repeated_calls_in_loop_have_bounded_termination_work() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("print");
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        format!(
            r"def noop(i=1):
    return i

def f(x):
    for i in [1, 2]:
{}        print(x, i)

f(noop)
",
            "        x(i)\n".repeat(14)
        ),
    );
    TERMINATION_VISITS.set(Some(0));
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    let visits = TERMINATION_VISITS.take().unwrap();
    assert!(visits > 0, "flow analysis was skipped");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn termination_respects_definition_identity_and_load_aliases() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("fail");
    let mut db = builder.build();
    let info = FileInfo {
        api_context: APIContext::Bzl,
        is_external: false,
    };
    db.create_file(
        FileId(0),
        info.clone(),
        "def stop():\n    fail(\"missing\")\n".into(),
    );
    db.register_load(":lib.bzl", FileId(0));
    db.create_file(
        FileId(1),
        info.clone(),
        "load(\":lib.bzl\", renamed = \"stop\")\nexported = renamed\n".into(),
    );
    db.register_load(":middle.bzl", FileId(1));
    let file = db.create_file(
        FileId(2),
        info,
        r#"
load(":lib.bzl", imported = "stop")
load(":middle.bzl", "exported")

def stop():
    fail("missing")

def recurse():
    recurse()

def local(x: int | None):
    if x == None:
        stop()
    after_local = x
    return after_local

def from_load(x: int | None):
    if x == None:
        imported()
    after_import = x
    return after_import

def from_reexport(x: int | None):
    if x == None:
        exported()
    after_export = x
    return after_export

def shadowed(x: int | None, fail):
    if x == None:
        fail("missing")
    after_shadow = x
    return after_shadow

def mutable(x: int | None):
    call = stop
    call = lambda: None
    if x == None:
        call()
    after_mutable = x
    return after_mutable

def cycle(x: int | None):
    if x == None:
        recurse()
    after_cycle = x
    return after_cycle

def conditional(x: int | None, flag: bool):
    call = stop
    if flag:
        call = lambda: None
    if x == None:
        call()
    after_conditional = x
    return after_conditional

def sometimes(flag):
    if flag:
        return
    fail("missing")

def first_returns(x: int | None, flag: bool):
    if x == None:
        sometimes(flag)
    after_return = x
    return after_return

def lambda_wrapper(x: int | None):
    fn = lambda: fail("missing")
    if x == None:
        fn()
    after_lambda = x
    return after_lambda

def log_and_stop(log):
    log()
    fail("missing")

def with_log(x: int | None, log):
    if x == None:
        log_and_stop(log)
    after_log = x
    return after_log

def narrow(fn, x: int | None):
    if x == None:
        fn()
    return x

def noop():
    pass

with_stop = narrow(stop, 1)
without_stop = narrow(noop, None)
"#
        .into(),
    );
    let type_after = |db: &crate::test_database::TestDatabase, name: &str| {
        let sema = crate::Semantics::new(db);
        sema.parse(file)
            .tree(db)
            .syntax()
            .descendants()
            .filter_map(pesto_syntax::ast::AssignStmt::cast)
            .find_map(|s| {
                let lhs = s.lhs()?;
                if lhs.syntax().text() != name {
                    return None;
                }
                sema.type_of_expr(file, &lhs)
            })
            .unwrap()
            .display(db)
            .to_string()
    };
    for (name, expected) in [
        ("after_local", "int"),
        ("after_import", "int"),
        ("after_export", "int"),
        ("after_shadow", "None | int"),
        ("after_mutable", "None | int"),
        ("after_cycle", "None | int"),
        ("after_conditional", "None | int"),
        ("after_return", "None | int"),
        ("after_lambda", "int"),
        ("after_log", "int"),
        ("with_stop", "int"),
        ("without_stop", "None | int"),
    ] {
        assert_eq!(type_after(&db, name), expected, "{name}");
    }

    // Reversing the imported definition must invalidate both direct and
    // re-exported proofs, even when the importing file is unchanged.
    let gcx = std::sync::Arc::clone(&db.gcx);
    let guard = gcx.cancel();
    db.update_file(FileId(0), "def stop():\n    pass\n".into());
    drop(guard);
    assert_eq!(type_after(&db, "after_import"), "None | int");
    assert_eq!(type_after(&db, "after_export"), "None | int");
    assert_eq!(type_after(&db, "after_local"), "int");
}

#[test]
fn prefetch_and_reporting_are_idempotent() {
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        "def wrong():\n    # type: () -> int\n    return \"bad\"\n\nother = undefined_name\n"
            .into(),
    );
    let read = || db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    let first = read();
    assert!(
        first
            .iter()
            .any(|d| d.message.contains("declared return type"))
    );
    assert!(first.iter().any(|d| d.message.contains("undefined_name")));
    assert_eq!(read(), first);
    assert_eq!(read(), first);
}

#[test]
fn shared_predecessors_in_provisional_flow_are_visited_once() {
    // When resolving a parameter from its callers, the global flow cache
    // must not be populated. This still needs to visit shared predecessors
    // once instead of walking all 2^14 paths through the conditionals.
    let mut db = TestDatabaseBuilder::default().build();
    let info = FileInfo {
        api_context: APIContext::Bzl,
        is_external: false,
    };
    db.create_file(
        FileId(0),
        info.clone(),
        format!(
            r"def identity(x):
    return x

def caller(flag: bool, value: int):
    identity(0)
{}    return identity(value)
",
            "    if flag:\n        pass\n".repeat(14)
        ),
    );
    db.register_load(":library.bzl", FileId(0));
    let file = db.create_file(
        FileId(1),
        info,
        "load(\":library.bzl\", \"identity\")\nresult = identity(1)\n".into(),
    );
    TERMINATION_VISITS.set(Some(0));
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    let visits = TERMINATION_VISITS.take().unwrap();
    assert!(visits > 0, "flow analysis was skipped");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

mod strict;

mod bazel_rules;
