//! Small rule and macro fixtures derived from the Pesto and Bolt workspaces.
use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::File;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_test_util::FixtureType;

use crate::DisplayWithDb;
use crate::Semantics;
use crate::Type;
use crate::test_database::TestDatabase;
use crate::test_database::TestDatabaseBuilder;

fn fixture(input: &str) -> (TestDatabase, File) {
    let mut builder = TestDatabaseBuilder::default();
    for func in ["rule", "provider", "transition", "select", "Label"] {
        builder.add_function(func);
    }
    builder.add_type(FixtureType::new("File", vec![("path", "string")], vec![]));
    builder.add_type(FixtureType::new("Label", vec![], vec![]));
    builder.add_type(FixtureType::new("transition", vec![], vec!["and_then"]));
    builder.add_type(FixtureType::new("Target", vec![], vec![]));
    builder.add_type(FixtureType::new(
        "ctx",
        vec![
            ("attr", "struct"),
            ("file", "struct"),
            ("files", "struct"),
            ("executable", "struct"),
            ("outputs", "struct"),
        ],
        vec![],
    ));
    builder.add_type(FixtureType::new(
        "attr",
        vec![],
        vec![
            "label",
            "label_list",
            "label_keyed_string_dict",
            "int",
            "output_list",
        ],
    ));
    builder.add_global("attr", "attr");
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        input.to_string(),
    );
    (db, file)
}

fn expression(db: &TestDatabase, file: File, text: &str) -> Type {
    let sema = Semantics::new(db);
    let expr = sema
        .parse(file)
        .tree(db)
        .syntax()
        .descendants()
        .filter_map(ast::Expression::cast)
        .find(|expr| expr.syntax().text() == text)
        .unwrap_or_else(|| panic!("no expression {text}"));
    sema.type_of_expr(file, &expr).unwrap()
}

fn check(db: &TestDatabase, file: File, expected: &[(&str, &str)]) {
    for &(expr, ty) in expected {
        assert_eq!(
            expression(db, file, expr).display(db).to_string(),
            ty,
            "{expr}"
        );
    }
}

fn fields(db: &TestDatabase, file: File, expr: &str) -> Vec<String> {
    expression(db, file, expr)
        .fields(db)
        .into_iter()
        .map(|(field, _)| field.name(db).as_str().to_string())
        .collect()
}

#[test]
fn image_rule_tracks_dictionary_items_and_executable_attrs() {
    let (db, file) = fixture(
        r#"
def _impl(ctx):
    tool = ctx.executable._mkdisk
    not_a_tool = ctx.executable.size_mb
    for target, dest_path in ctx.attr.files.items():
        src = target.files.to_list()[0]
        dest = dest_path
fat32_image = rule(implementation = _impl, attrs = {
    "files": attr.label_keyed_string_dict(allow_files = True, mandatory = True),
    "size_mb": attr.int(default = 64),
    "_mkdisk": attr.label(cfg = "exec", default = Label("//tools:mkdisk"), executable = True),
})
"#,
    );
    check(
        &db,
        file,
        &[
            ("ctx.attr.files", "dict[Target, string]"),
            ("ctx.attr.files.items()", "list[tuple[Target, string]]"),
            ("target.files.to_list()[0]", "File"),
            ("dest", "string"),
            ("ctx.executable._mkdisk", "File"),
            ("ctx.executable.size_mb", "Unknown"),
        ],
    );
    assert_eq!(fields(&db, file, "ctx.executable"), ["_mkdisk"]);
    assert_eq!(
        fields(&db, file, "ctx.attr")
            .iter()
            .filter(|name| *name == "files")
            .count(),
        1
    );
}

#[test]
fn platform_transition_projects_only_declared_single_file_inputs() {
    let (db, file) = fixture(
        r#"
def _transition(settings, attr):
    return {"//command_line_option:platforms": [str(attr.target_platform)]}
platform = transition(implementation = _transition, inputs = [], outputs = ["//command_line_option:platforms"])
def _impl(ctx):
    src = ctx.file.target
    paths = ctx.files.srcs
    wrong = ctx.file.srcs
    files = ctx.outputs.images
    plain = ctx.attr.target_platform
platform_transition_file = rule(implementation = _impl, attrs = {
    "target": attr.label(allow_single_file = True, cfg = platform, mandatory = True),
    "target_platform": attr.label(mandatory = True),
    "srcs": attr.label_list(),
    "images": attr.output_list(),
})
"#,
    );
    check(
        &db,
        file,
        &[
            ("attr.target_platform", "Label"),
            ("ctx.file.target", "File"),
            ("ctx.files.srcs", "list[File]"),
            ("ctx.file.srcs", "Unknown"),
            ("ctx.outputs.images", "list[File]"),
            ("ctx.attr.target_platform", "Target"),
        ],
    );
    assert_eq!(fields(&db, file, "ctx.file"), ["target"]);
}

#[test]
fn select_preserves_branch_types_without_conflating_unknown_and_empty() {
    let (db, file) = fixture(
        r#"
common = select({"//a": ["hello"], "//conditions:default": []})
mixed = select({"//a": 12, "//conditions:default": "text"})
"#,
    );
    check(
        &db,
        file,
        &[("common", "list[string]"), ("mixed", "int | string")],
    );
}

#[test]
fn providers_preserve_field_types_per_construction() {
    let (db, file) = fixture(
        r#"
ImageInfo = provider(fields = {"path": "Written file", "size": "File size"})
one = ImageInfo(path = "image.img", size = 64)
two = ImageInfo(path = 42)
n = one.size
other = two.path
unknown = two.size
def consume(info):
    # type: (ImageInfo) -> None
    pass
consume(one)
"#,
    );
    check(
        &db,
        file,
        &[
            ("one.size", "int"),
            ("two.path", "int"),
            ("two.size", "Unknown"),
        ],
    );
    let messages = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(
        !messages
            .iter()
            .any(|d| d.message.contains("not assignable")),
        "{messages:?}"
    );
}

#[test]
fn shared_transition_does_not_pick_an_arbitrary_owner() {
    let (db, file) = fixture(
        r#"
def _transition(settings, attr):
    return {"//flag": str(attr.value)}
shared = transition(implementation = _transition, inputs = [], outputs = ["//flag"])
def _impl(ctx):
    pass
first = rule(implementation = _impl, cfg = shared, attrs = {"value": attr.int()})
second = rule(implementation = _impl, cfg = shared, attrs = {"value": attr.label()})
"#,
    );
    check(&db, file, &[("attr.value", "Unknown")]);
}

#[test]
fn provider_list_fields_and_raw_constructors_are_typed_separately() {
    let (db, file) = fixture(
        r#"
def init(value):
    return {"value": str(value)}

Checked, raw = provider(fields = ["value"], init = init)
converted = Checked(value = 1)
direct = raw(value = 2)
a = converted.value
b = direct.value
"#,
    );
    check(
        &db,
        file,
        &[("converted.value", "Unknown"), ("direct.value", "int")],
    );
    assert_eq!(fields(&db, file, "direct"), ["value"]);
}

#[test]
fn file_projections_distinguish_optional_and_explicitly_disabled_inputs() {
    let (db, file) = fixture(
        r#"
def _impl(ctx):
    maybe = ctx.file.config
    disabled = ctx.executable.data
    other = ctx.file.data
tool = rule(implementation = _impl, attrs = {
    "config": attr.label(allow_single_file = [".cfg"], default = None),
    "data": attr.label(allow_single_file = False, executable = False),
})
"#,
    );
    check(
        &db,
        file,
        &[
            ("ctx.file.config", "File | None"),
            ("ctx.executable.data", "Unknown"),
            ("ctx.file.data", "Unknown"),
        ],
    );
    assert_eq!(fields(&db, file, "ctx.file"), ["config"]);
    assert!(fields(&db, file, "ctx.executable").is_empty());
}

#[test]
fn select_cannot_ignore_unknown_values_or_dynamic_keys() {
    let (db, file) = fixture(
        r#"
def choose(key, value):
    missing = select({"//a": 12, "//conditions:default": value})
    dynamic = select({"//a": 12, key: "text"})
    return [missing, dynamic]
"#,
    );
    check(&db, file, &[("missing", "Unknown"), ("dynamic", "Unknown")]);
}

#[test]
fn same_provider_joins_fields_without_duplicating_nominal_type() {
    let (db, file) = fixture(
        r#"
Info = provider(fields = {"value": "value", "tag": "tag"})
def choose(flag):
    info = Info(value = 1, tag = "left") if flag else Info(value = "x")
    v = info.value
    t = info.tag
"#,
    );
    check(
        &db,
        file,
        &[
            ("info", "Info"),
            ("info.value", "int | string"),
            ("info.tag", "Unknown"),
        ],
    );
    assert_eq!(fields(&db, file, "info"), ["value", "tag"]);
}

#[test]
fn transition_is_a_named_object_and_cfg_still_accepts_strings() {
    let (db, file) = fixture(
        r#"
def _impl(settings, attr):
    return {"//flag": "x"}
platform = transition(implementation = _impl, inputs = [], outputs = ["//flag"])
target = attr.label(cfg = platform)
exec_tool = attr.label(cfg = "exec")
def use_transition(value):
    # type: (transition) -> None
    pass
def use_cfg(value):
    # type: (transition | string | None) -> None
    pass
use_transition(platform)
use_cfg(platform)
use_cfg("target")
use_cfg(None)
"#,
    );
    check(&db, file, &[("platform", "transition")]);
    assert_eq!(fields(&db, file, "platform"), ["and_then"]);
    let ty = expression(&db, file, "platform");
    let string = expression(&db, file, r#""target""#);
    assert!(!crate::typeck::assign_tys(&db, &string.ty, &ty.ty));
    assert!(!crate::typeck::assign_tys(&db, &ty.ty, &string.ty));
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
