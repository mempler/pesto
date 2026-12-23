//! Positive and negative cases for optional values and annotated exits.
use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::Diagnostic;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_test_util::FixtureType;

use crate::InferenceOptions;
use crate::test_database::TestDatabase;
use crate::test_database::TestDatabaseBuilder;
use crate::typeck::Ty;
use crate::typeck::assign_tys;

fn database(preview: bool) -> TestDatabase {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("rule");
    builder.add_type(FixtureType::new("Label", vec![], vec![]));
    builder.set_inference_options(InferenceOptions {
        allow_unused_definitions: true,
        preview_diagnostics: preview,
        ..Default::default()
    });
    builder.build()
}

fn diagnostics(source: &str, preview: bool) -> Vec<Diagnostic> {
    let mut db = database(preview);
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        source.to_owned(),
    );
    let mut result = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    result.sort_by_key(|d| d.range.range.start());
    result
}

fn spans<'a>(source: &'a str, diagnostics: &[Diagnostic]) -> Vec<&'a str> {
    diagnostics
        .iter()
        .map(|d| &source[std::ops::Range::<usize>::from(d.range.range)])
        .collect()
}

#[test]
fn every_known_source_arm_must_fit_the_target() {
    let db = database(true);
    let mixed = Ty::union([Ty::int(), Ty::string()].into_iter());
    let optional = Ty::union([Ty::none(), Ty::int()].into_iter());
    let broader = Ty::union([Ty::int(), Ty::string(), Ty::none()].into_iter());
    assert!(assign_tys(&db, &mixed, &broader));
    assert!(assign_tys(&db, &optional, &broader));
    assert!(assign_tys(&db, &Ty::int(), &mixed));
    assert!(!assign_tys(&db, &mixed, &Ty::int()));
    assert!(!assign_tys(&db, &optional, &Ty::int()));
    assert!(!assign_tys(&db, &Ty::list(mixed), &Ty::list(Ty::string())));
    let incomplete = Ty::union([Ty::unknown(), Ty::string()].into_iter());
    assert!(!assign_tys(&db, &incomplete, &Ty::int()));
    assert!(assign_tys(&db, &incomplete, &Ty::string()));
    assert!(assign_tys(&db, &Ty::unknown(), &Ty::int()));
    assert!(assign_tys(&db, &Ty::any(), &Ty::int()));
    assert!(assign_tys(&db, &Ty::never(), &Ty::int()));
}

#[test]
fn union_arguments_and_returns_respect_guards() {
    let source = r#"
def wants_int(n: int):
    pass

def use(x: int | None, y: int | string) -> int:
    wants_int(x)
    wants_int(y)
    if x == None:
        return 0
    wants_int(x)
    return y
"#;
    assert_eq!(diagnostics(source, false), []);
    let found = diagnostics(source, true);
    assert_eq!(spans(source, &found), ["x", "y", "y"], "{found:#?}");
    assert!(found[0].message.contains("parameter"));
    assert!(found[2].message.contains("declared return type"));
}

#[test]
fn optional_members_and_operators_report_unsafe_paths_once() {
    let source = r#"
def bad(text: string | None, count: int | None):
    text.upper()
    text[0]
    count + 1
    2 * count

def guarded(text: string | None, count: int | None):
    if text != None:
        text.upper()
        text[0]
    if count == None:
        return
    count + 1
    2 * count
"#;
    assert_eq!(diagnostics(source, false), []);
    let found = diagnostics(source, true);
    assert_eq!(
        spans(source, &found),
        ["text.upper", "text[0]", "count + 1", "2 * count"],
        "{found:#?}"
    );
    assert!(found.iter().all(|d| d.message.contains("None")));
}

#[test]
fn implicit_none_is_checked_only_on_reachable_exits() {
    let source = r#"
def partial(flag: bool) -> int:
    if flag:
        return 1

def loop(values):
    # type: (list[int]) -> int
    for value in values:
        return value

def empty() -> int:
    pass

def optional(flag: bool) -> int | None:
    if flag:
        return 1

def stop():
    fail("stop")

def complete(flag: bool) -> int:
    if flag:
        return 1
    else:
        stop()

def constant() -> int:
    if True:
        return 2

def nested() -> int:
    def inner() -> int:
        pass
    return 3
"#;
    assert_eq!(diagnostics(source, false), []);
    let found = diagnostics(source, true);
    assert_eq!(
        spans(source, &found),
        ["partial", "loop", "empty", "inner"],
        "{found:#?}"
    );
    assert!(
        found
            .iter()
            .all(|d| d.message.contains("None") && d.message.contains("int"))
    );
}

#[test]
fn dynamic_values_and_proven_nonreturning_guards_are_safe() {
    let source = r#"
def stop():
    fail("stop")

def guarded(text: string | None, count: int | None) -> int:
    if text == None:
        stop()
    text.upper()
    if count == None:
        fail("bad")
    return count + 1

def dynamic(value: Unknown) -> int:
    value.field
    return value

def exits() -> int:
    return fail("never returns")
"#;
    assert_eq!(diagnostics(source, true), []);
}

#[test]
fn union_slice_bounds_and_short_circuit_guards() {
    let source = r#"
def example(text: string, start: int | None, end: int | string, label: string | None):
    text[start:]
    text[:end]
    label != None and label.upper()
    "%s" % start
    1 + start if start != None else 0
"#;
    assert_eq!(diagnostics(source, false), []);
    let found = diagnostics(source, true);
    assert_eq!(spans(source, &found), ["end"], "{found:#?}");
}

#[test]
fn fallthrough_distinguishes_proven_exits_from_shadowed_calls() {
    let source = r#"
def stop() -> None:
    fail("stop")

def annotated_wrapper() -> int:
    stop()

def assigned() -> int:
    result = fail("stop")

def conditional(flag: bool) -> int:
    if False:
        pass
    elif flag:
        return 2
    else:
        (fail("stop"))

def shadowed(fail) -> int:
    fail("can return")

def sometimes(flag: bool) -> int:
    if flag:
        return 1
    elif False:
        fail("unreachable")
"#;
    assert_eq!(diagnostics(source, false), []);
    let found = diagnostics(source, true);
    assert_eq!(
        spans(source, &found),
        ["shadowed", "sometimes"],
        "{found:#?}"
    );
}

#[test]
fn literal_addition_widens_only_when_the_sum_exceeds_storage() {
    super::check_infer(
        "9223372036854775807 + 1\n1 + 2",
        expect_test::expect![[r#"
            0..19 "9223372036854775807": Literal[9223372036854775807]
            22..23 "1": Literal[1]
            0..23 "9223372036854775807 + 1": int
            24..25 "1": Literal[1]
            28..29 "2": Literal[2]
            24..29 "1 + 2": Literal[3]
        "#]],
    );
}

#[test]
fn bolt_visibility_can_request_the_rule_default_through_kwargs() {
    let source = r#"
def _impl(ctx):
    pass

binary = rule(implementation = _impl)
platform_transition_file = rule(implementation = _impl)

def cc_binary(**attrs):
    binary(**attrs)

def kernel_cc_binary(name, visibility = None, **kwargs):
    cc_binary(name = name + "_elf", visibility = visibility, **kwargs)
    platform_transition_file(name = name, visibility = visibility)

def uefi_cc_binary(name, visibility: list[Label] | None):
    cc_binary(name = name + "_raw", visibility = visibility)
    platform_transition_file(name = name, **{"visibility": visibility})
"#;
    assert_eq!(diagnostics(source, false), []);
    assert_eq!(diagnostics(source, true), []);
}

#[test]
fn rule_defaults_do_not_exempt_mandatory_attributes_or_typed_functions() {
    let source = r#"
def _impl(ctx):
    pass

binary = rule(implementation = _impl)

def cc_binary(**attrs):
    binary(**attrs)

def typed(visibility: list[Label]):
    pass

def forward_typed(**kwargs):
    typed(**kwargs)

def mixed(**kwargs):
    binary(name = "mixed", **kwargs)
    typed(**kwargs)

def bad(maybe_name: string | None, invalid: list[Label] | int | None, labels: list[Label] | None):
    binary(name = maybe_name, visibility = invalid)
    cc_binary(name = maybe_name, visibility = invalid)
    typed(visibility = labels)
    forward_typed(visibility = labels)
    mixed(visibility = labels)
"#;
    assert_eq!(diagnostics(source, false), []);
    let found = diagnostics(source, true);
    assert_eq!(
        spans(source, &found),
        [
            "maybe_name",
            "invalid",
            "maybe_name",
            "invalid",
            "labels",
            "labels",
            "labels",
        ],
        "{found:#?}"
    );
}
