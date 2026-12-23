//! Reuse across edits to previously opaque bindings and lexical scopes.
use super::*;

#[test]
fn indirect_module_alias_chain_tracks_target_and_callers() {
    let source = "def left(x):\n    return x\ndef right(x):\n    return False\nfirst = left\nchosen = first\ndef run():\n    return chosen(7)\nspare = 0\n";
    for (symbol, call) in [("run", "run()"), ("chosen", "chosen(7)")] {
        let main = format!("load('//:lib.bzl', '{symbol}')\nout = {call}\n");
        let setup = |body: &str| project(&[("//:main.bzl", &main), ("//:lib.bzl", body)]);
        let mut a = setup(source);
        let first = read(&a, &main);
        let moved = format!("prefix = 0\n{source}");
        edit(&mut a, &[(1, &moved)]);
        assert_warm(&a, &main, first.clone());
        for body in [
            moved.replace("return x", "return 'new'"),
            moved.replace("first = left", "first = right"),
            moved.replace("chosen = first", "chosen = first\nchosen = right"),
            moved.replace("chosen = first", "chosen = missing"),
            moved.replace("first = left", "first = chosen"),
            moved.replace("spare = 0", "sample = left('changed')"),
            source.to_owned(),
        ] {
            edit(&mut a, &[(1, &body)]);
            let expected = read(&setup(&body), &main);
            if body.contains("return 'new'") {
                assert_ne!(expected, first);
            }
            assert_eq!(read(&a, &main), expected, "{body}");
        }
    }
}

#[test]
fn repeated_bindings_track_order_and_visible_argument_sources() {
    let main = "load('//:lib.bzl', 'pick')\nout = pick()\n";
    let setup = |lib: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", lib)]);
    for source in [
        "VALUE = 1\nVALUE = 'last'\ndef pick():\n    return VALUE\n",
        "VALUE = 1\nVALUE = 'last'\ndef identity(x):\n    return x\nsample = identity(VALUE)\ndef pick():\n    return identity(3)\n",
    ] {
        let mut a = setup(source);
        let initial = read(&a, main);
        let shifted = format!("prefix = True\n{source}");
        edit(&mut a, &[(1, &shifted)]);
        assert_warm(&a, main, initial.clone());
        for body in [
            shifted.replace("'last'", "False"),
            shifted.replace("VALUE = 1\nVALUE = 'last'", "VALUE = 'last'\nVALUE = 1"),
            shifted.replace("VALUE = 'last'\n", ""),
            shifted.replace("VALUE = 1\nVALUE = 'last'\n", "VALUE, extra = (False, 1)\n"),
            source.to_owned(),
        ] {
            edit(&mut a, &[(1, &body)]);
            let fresh = read(&setup(&body), main);
            if !source.contains("identity") && body.contains("False") {
                assert_ne!(fresh, initial);
            }
            assert_eq!(read(&a, main), fresh, "{body}");
        }
    }
}

#[test]
fn repeated_binding_argument_tracks_moving_the_call_across_a_rebinding() {
    let main = "load('//:lib.bzl', 'identity')\nout = identity(123)\n";
    let lib =
        "def identity(x):\n    return x\nVALUE = 1\nsample = identity(VALUE)\nVALUE = 'later'\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let evidence = |a: &Analysis| {
        let p = FilePosition {
            file_id: FileId(1),
            pos: u32::try_from(lib.find("return x").unwrap() + 7)
                .unwrap()
                .into(),
        };
        let check = |s: crate::AnalysisSnapshot| s.explain_type(p).unwrap().unwrap().evidence;
        let value = check(a.snapshot());
        assert_eq!(value, check(a.interactive_snapshot()));
        value
    };
    let mut a = setup(lib);
    let initial = read(&a, main);
    let old = evidence(&a);
    let shifted = format!("{lib}other = 3\n");
    edit(&mut a, &[(1, &shifted)]);
    assert_warm(&a, main, initial);
    let moved = lib.replace(
        "sample = identity(VALUE)\nVALUE = 'later'",
        "VALUE = 'later'\nsample = identity(VALUE)",
    );
    edit(&mut a, &[(1, &moved)]);
    let fresh = setup(&moved);
    assert_eq!(read(&a, main), read(&fresh, main));
    let expected = evidence(&fresh);
    assert_ne!(old, expected);
    assert_eq!(evidence(&a), expected);
}

#[test]
fn unpacked_bindings_do_not_hide_siblings_or_rebindings() {
    let main = "load('//:lib.bzl', 'pick')\nout = pick()\n";
    let lib = "VALUE, (unused, flag) = (7, (2, False))\ndef pick():\n    return VALUE\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut a = setup(lib);
    let initial = read(&a, main);
    let edited = format!("{lib}other = 1\n");
    edit(&mut a, &[(1, &edited)]);
    assert_warm(&a, main, initial.clone());
    for body in [
        edited.replace('7', "'new'"),
        edited.replace("VALUE, (unused, flag)", "unused, (VALUE, flag)"),
        format!("VALUE = 'old'\n{edited}"),
        lib.to_owned(),
    ] {
        edit(&mut a, &[(1, &body)]);
        let fresh = read(&setup(&body), main);
        if body.contains("'new'") {
            assert_ne!(fresh, initial);
        }
        assert_eq!(read(&a, main), fresh);
    }
}

#[test]
fn opaque_container_imports_survive_sibling_edits_and_refresh_through_aliases() {
    let main = "load('//:wrapper.bzl', 'first')\nout = first()\ncheck = out + 1\n";
    let wrapper = "load('//:data.bzl', items = 'DATA')\ndef first():\n    return items[0]\n";
    let setup = |api: &str, data: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:wrapper.bzl", api),
            ("//:data.bzl", data),
        ])
    };
    for source in ["DATA = [1, 2]\n", "DATA = (1, 2)\n"] {
        let mut a = setup(wrapper, source);
        let initial = read(&a, main);
        let api = format!("{wrapper}extra = 123\n");
        edit(&mut a, &[(1, &api)]);
        assert_warm(&a, main, initial.clone());
        let shifted = format!("prefix = True\n{source}");
        edit(&mut a, &[(2, &shifted)]);
        assert_warm(&a, main, initial.clone());
        let changed = shifted.replace("1, 2", "'a', 'b'");
        edit(&mut a, &[(2, &changed)]);
        let fresh = read(&setup(&api, &changed), main);
        assert_ne!(fresh, initial);
        assert_eq!(read(&a, main), fresh);
        edit(&mut a, &[(2, source)]);
        assert_eq!(read(&a, main), initial);
    }
}

#[test]
fn opaque_imports_do_not_cool_unrelated_reads_on_the_same_route() {
    let main = "load('//:wrapper.bzl', 'stable')\nout = stable()\n";
    let client = "load('//:wrapper.bzl', 'field')\nout = field()\n";
    let wrapper = "load('//:data.bzl', raw = 'DATA', 'VALUE')\ndef field():\n    return raw['x']\ndef stable():\n    return VALUE\n";
    let data = "VALUE = 42\nDATA = {'x': 7}\n";
    let setup = |api: &str, data: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:wrapper.bzl", api),
            ("//:data.bzl", data),
            ("//:client.bzl", client),
        ])
    };
    let pos = FilePosition {
        file_id: FileId(3),
        ..out(client)
    };
    let mut a = setup(wrapper, data);
    let stable = read(&a, main);
    let first = read_at(&a, pos);
    let api = format!("{wrapper}other = 0\n");
    edit(&mut a, &[(1, &api)]);
    assert_warm(&a, main, stable.clone());
    let before = counter(&a.inference_stats(), "file_misses");
    assert_eq!(read_at(&a, pos), first);
    assert_eq!(counter(&a.inference_stats(), "file_misses"), before);
    let shifted = format!("prefix = 1\n{}", data.replace('7', "'next'"));
    edit(&mut a, &[(2, &shifted)]);
    assert_warm(&a, main, stable);
    let expected = read_at(&setup(&api, &shifted), pos);
    assert_ne!(expected, first);
    assert_eq!(read_at(&a, pos), expected);
    let last = shifted.replace("42", "False");
    edit(&mut a, &[(2, &last)]);
    assert_eq!(read(&a, main), read(&setup(&api, &last), main));
}

#[test]
fn nested_calls_follow_captures_after_both_definitions_move() {
    let main = "load('//:lib.bzl', 'outer')\nout = outer(True)\n";
    let setup = |main: &str, body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let source = "\
VALUE = 1
def outer(arg):
    def inner():
        return (arg, VALUE)
    return inner()

def other():
    return False
";
    let mut analysis = setup(main, source);
    let original = read(&analysis, main);
    let edited = source.replace("return False", "return 0");
    edit(&mut analysis, &[(1, &edited)]);
    assert_warm(&analysis, main, original.clone());

    let shifted = format!("prefix = 0\n{edited}");
    edit(&mut analysis, &[(1, &shifted)]);
    assert_eq!(read(&setup(main, &shifted), main), original);
    assert_warm(&analysis, main, original.clone());

    // Force a new specialization to read the moved inner definition.
    let caller = main.replace("outer(True)", "outer(42)");
    edit(&mut analysis, &[(0, &caller)]);
    let mut previous = read(&setup(&caller, &shifted), &caller);
    assert_ne!(previous.0, original.0);
    assert_eq!(read(&analysis, &caller), previous);

    let changed = shifted.replace("VALUE = 1", "VALUE = 'changed'");
    let inner = changed.replace("(arg, VALUE)", "(VALUE, arg)");
    for body in [&changed, &inner] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup(&caller, body), &caller);
        assert_ne!(fresh.0, previous.0, "{body}");
        assert_eq!(read(&analysis, &caller), fresh);
        previous = fresh;
    }
}

#[test]
fn local_alias_follows_new_caller_evidence_and_switches_targets() {
    let main = "load('//:lib.bzl', 'dispatch')\nout = dispatch()\ncheck = out + 1\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let source = "\
def identity(value):
    return value

def alternative(value):
    return False

def dispatch():
    chosen = identity
    return chosen(42)

def other():
    return 0
";
    let mut analysis = setup(source);
    let mut previous = read(&analysis, main);
    let edited = source.replace("return 0", "return 1");
    edit(&mut analysis, &[(1, &edited)]);
    assert_warm(&analysis, main, previous.clone());

    // Direct calls contribute evidence even when dispatch calls via an alias.
    let caller = format!("{edited}\nsample = identity('input')\n");
    let switched = caller.replace("chosen = identity", "chosen = alternative");
    let changed = switched.replace("return False", "return 7");
    for body in [&caller, &switched, &changed] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup(body), main);
        assert_ne!(fresh.0, previous.0, "{body}");
        assert_eq!(read(&analysis, main), fresh);
        previous = fresh;
    }
}

#[test]
fn conditional_callee_tracks_both_parameterized_targets() {
    let main = "load('//:lib.bzl', 'dispatch')\nout = dispatch(True)\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let source = "\
def left(value):
    return 1

def right(value):
    return 'text'

def dispatch(flag):
    return (left if flag else right)(42)

def other():
    return 0
";
    let mut analysis = setup(source);
    let mut previous = read(&analysis, main);
    let edited = source.replace("return 0", "return 2");
    edit(&mut analysis, &[(1, &edited)]);
    assert_warm(&analysis, main, previous.clone());

    let right = edited.replace("return 'text'", "return None");
    let left = right.replace("return 1", "return 'new'");
    for body in [&right, &left] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup(body), main);
        assert_ne!(fresh.0, previous.0, "{body}");
        assert_eq!(read(&analysis, main), fresh);
        previous = fresh;
    }
}

#[test]
fn removing_a_shadowing_definition_restores_the_import() {
    let main = "load('//:lib.bzl', 'pick')\nout = pick()\n";
    let clean = "load('//:source.bzl','value')\ndef pick():\n    return value()\n";
    let shadowed = format!("{clean}def value():\n    return 'shadow'\n");
    let setup = |body: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:source.bzl", "def value():\n    return 7\n"),
        ])
    };
    let inspect = |a: &Analysis| {
        for s in [a.snapshot(), a.interactive_snapshot()] {
            s.diagnostics(FileId(1)).unwrap();
        }
        read(a, main)
    };
    let mut a = setup(&shadowed);
    let mut before = inspect(&a);
    for lib in [clean, &shadowed, clean] {
        edit(&mut a, &[(1, lib)]);
        let expected = inspect(&setup(lib));
        assert_ne!(before, expected);
        assert_eq!(inspect(&a), expected);
        before = expected;
    }
}

#[test]
fn callbacks_in_parameters_follow_named_arguments_and_their_captures() {
    let main = "load('//:lib.bzl','dispatch')\nout = dispatch()\n";
    let lib = "VALUE = 1\ndef left():\n    return VALUE\ndef right():\n    return False\ndef apply(callback):\n    return callback()\ndef dispatch():\n    return apply(left)\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut a = setup(lib);
    let mut previous = read(&a, main);
    let shifted = format!("prefix = 0\n{lib}");
    edit(&mut a, &[(1, &shifted)]);
    assert_warm(&a, main, previous.clone());
    for body in [
        shifted.replace("VALUE = 1", "VALUE = 'change'"),
        shifted.replace("apply(left)", "apply(right)"),
        lib.to_owned(),
    ] {
        edit(&mut a, &[(1, &body)]);
        let expected = read(&setup(&body), main);
        assert_ne!(previous, expected);
        assert_eq!(read(&a, main), expected);
        previous = expected;
    }
}

#[test]
fn calls_with_different_captures_do_not_share_inner_specializations() {
    let lib = "def outer(x):\n    def inner(y):\n        return x, y\n    ignored = inner(0)\n    return inner('item')\n";
    for args in ["outer(1), outer('s')", "outer('s'), outer(1)"] {
        let main = format!("load('//:lib.bzl','outer')\nout = ({args})\n");
        let setup = |body: &str| project(&[("//:main.bzl", &main), ("//:lib.bzl", body)]);
        let mut a = setup(lib);
        let before = read(&a, &main);
        let expected = if args.starts_with("outer(1)") {
            "tuple[tuple[int, string], tuple[string, string]]"
        } else {
            "tuple[tuple[string, string], tuple[int, string]]"
        };
        assert_eq!(before.0, expected);
        let shifted = format!("prefix = 1\n{lib}");
        edit(&mut a, &[(1, &shifted)]);
        assert_warm(&a, &main, before);
        assert_eq!(read(&a, &main), read(&setup(&shifted), &main));
    }
}

#[test]
fn opaque_constructor_reexports_and_callbacks_refresh_field_locations() {
    for (main, lib) in [
        (
            "load('//:lib.bzl','build')\nout = build()\nfield = out.key\n",
            "load('//:bridge.bzl','make')\ndef build():\n    return make(key = 42)\n",
        ),
        (
            "load('//:lib.bzl','build')\nout = build(struct)\nfield = out.key\n",
            "def build(factory):\n    return factory(key = 42)\n",
        ),
    ] {
        let setup = |body: &str| {
            let mut a = project(&[
                ("//:main.bzl", main),
                ("//:lib.bzl", body),
                ("//:bridge.bzl", "load('//:alias.bzl','make')\n"),
                ("//:alias.bzl", "make = struct\n"),
            ]);
            a.set_builtin_defs(
                pesto_test_util::make_test_builtins(
                    vec!["struct"],
                    Vec::<(&str, &str)>::new(),
                    vec![],
                ),
                Default::default(),
            );
            a
        };
        let inspect = |a: &Analysis| {
            let pos = FilePosition {
                file_id: FileId(0),
                pos: u32::try_from(main.find("key").unwrap() + 1).unwrap().into(),
            };
            let _ = read(a, main);
            let links = a.snapshot().goto_definition(pos, false).unwrap();
            assert_eq!(
                links,
                a.interactive_snapshot()
                    .goto_definition(pos, false)
                    .unwrap()
            );
            links
        };
        let mut a = setup(lib);
        let prior = inspect(&a);
        let shifted = lib.replace("def build", "prefix = [1,2,3]\ndef build");
        edit(&mut a, &[(1, &shifted)]);
        let fresh = inspect(&setup(&shifted));
        assert!(fresh.is_some(), "{main}");
        assert_ne!(prior, fresh);
        assert_eq!(inspect(&a), fresh, "{main}");
    }
}

#[test]
fn an_opaque_read_can_become_a_stable_import_again() {
    let main = "load('//:lib.bzl','head')\nout = head()\n";
    let lib = "load('//:data.bzl','items')\ndef head():\n    return items[0]\ndef sibling():\n    return False\n";
    let setup = |data: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", lib),
            ("//:data.bzl", data),
        ])
    };
    let mut a = setup("items = {0: 'old'}\n");
    let previous = read(&a, main);
    let list = "items = [1,2]\n";
    edit(&mut a, &[(2, list)]);
    let expected = read(&setup(list), main);
    assert_ne!(expected, previous);
    assert_eq!(read(&a, main), expected);
    edit(&mut a, &[(2, "items = [1,2]\nother = False\n")]);
    assert_warm(&a, main, expected);
    let changed = "items = {0: True}\n";
    edit(&mut a, &[(2, changed)]);
    assert_eq!(read(&a, main), read(&setup(changed), main));
}

#[test]
fn branch_local_dispatch_depends_on_each_possible_definition() {
    let main = "load('//:lib.bzl','run')\nout = run(True)\n";
    let lib = "def one():\n    return 1\ndef two():\n    return 'two'\ndef run(flag):\n    if flag:\n        selected = one\n    else:\n        selected = two\n    return selected()\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut a = setup(lib);
    let first = read(&a, main);
    let shifted = format!("prefix = 0\n{lib}");
    edit(&mut a, &[(1, &shifted)]);
    assert_warm(&a, main, first.clone());
    for edited in [
        lib.replace("return 1", "return False"),
        lib.replace("'two'", "None"),
        lib.replace("selected = two", "selected = missing"),
    ] {
        edit(&mut a, &[(1, &edited)]);
        let fresh = read(&setup(&edited), main);
        assert_ne!(first, fresh);
        assert_eq!(read(&a, main), fresh);
    }
}

#[test]
fn a_new_unsupported_binding_disables_reuse_for_that_name_only() {
    let main = "load('//:lib.bzl','stable')\nout = stable()\n";
    let client = "load('//:lib.bzl','pick')\nout = pick()\n";
    let source =
        "VALUE = 1\nVALUE = 'other'\ndef pick():\n    return VALUE\ndef stable():\n    return 1\n";
    let setup = |body: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:client.bzl", client),
        ])
    };
    let mut a = setup(source);
    let stable = read(&a, main);
    let pos = FilePosition {
        file_id: FileId(2),
        ..out(client)
    };
    let _ = read_at(&a, pos);
    for changed in [
        "VALUE, VALUE = (1, 'other')",
        "VALUE = (1 + 1)\nVALUE = 'other'",
        "VALUE, _ = (True, 1)",
        "VALUE = 1\nVALUE = 'other'",
    ] {
        let body = source.replace("VALUE = 1\nVALUE = 'other'", changed);
        edit(&mut a, &[(1, &body)]);
        assert_warm(&a, main, stable.clone());
        assert_eq!(read_at(&a, pos), read_at(&setup(&body), pos));
    }
}

#[test]
fn computed_imports_retain_readers_until_the_opaque_source_changes() {
    let main = "load('//:lib.bzl','pick')\nout = pick()\n";
    for (source, expr, changed) in [
        ("value = 1 + 2\n", "value", "value = 'a' + 'b'\n"),
        (
            "def value(*args):\n    return 3\n",
            "value()",
            "def value(*args):\n    return 'new'\n",
        ),
    ] {
        let lib = format!("load('//:source.bzl','value')\ndef pick():\n    return {expr}\n");
        let setup = |api: &str, data: &str| {
            project(&[
                ("//:main.bzl", main),
                ("//:lib.bzl", api),
                ("//:source.bzl", data),
            ])
        };
        let mut a = setup(&lib, source);
        let before = read(&a, main);
        let shifted = format!("prefix = 3\n{lib}");
        edit(&mut a, &[(1, &shifted)]);
        assert_warm(&a, main, before.clone());
        edit(&mut a, &[(2, changed)]);
        let fresh = read(&setup(&shifted, changed), main);
        assert_ne!(before, fresh);
        assert_eq!(read(&a, main), fresh);
    }
}

#[test]
fn an_entirely_opaque_source_can_still_have_independent_indirect_readers() {
    let main = "load('//:lib.bzl','stable')\nout = stable()\n";
    let client = "load('//:lib.bzl','pick')\nout = pick()\n";
    let lib = "load('//:source.bzl','value')\ndef pick():\n    return value\ndef stable():\n    return 7\n";
    let setup = |body: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", lib),
            ("//:source.bzl", body),
            ("//:client.bzl", client),
        ])
    };
    let mut a = setup("value = 1 + 2\n");
    let stable = read(&a, main);
    let pos = FilePosition {
        file_id: FileId(3),
        ..out(client)
    };
    let first = read_at(&a, pos);
    let changed = "value = 'a' + 'b'\n";
    edit(&mut a, &[(2, changed)]);
    assert_warm(&a, main, stable);
    let expected = read_at(&setup(changed), pos);
    assert_ne!(first, expected);
    assert_eq!(read_at(&a, pos), expected);
}
