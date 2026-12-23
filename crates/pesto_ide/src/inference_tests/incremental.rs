//! Count memo hits and misses instead of asserting wall-clock thresholds.
use super::*;

mod flexible;

fn project(files: &[(&str, &str)]) -> Analysis {
    let inputs: Vec<_> = files
        .iter()
        .map(|(_, text)| (APIContext::Bzl, *text))
        .collect();
    let (analysis, loader) = create(&inputs);
    for (i, (path, _)) in files.iter().enumerate() {
        bind(&loader, path, FileId(u32::try_from(i).unwrap()));
    }
    analysis
}

fn edit(analysis: &mut Analysis, changes: &[(u32, &str)]) {
    let mut change = Change::default();
    for &(id, body) in changes {
        change.update_file(FileId(id), body.into());
    }
    analysis.apply_change(change);
}

fn out(text: &str) -> FilePosition {
    FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(text.rfind("out = ").unwrap() + 1)
            .unwrap()
            .into(),
    }
}

fn read(analysis: &Analysis, text: &str) -> (String, Vec<Diagnostic>) {
    read_at(analysis, out(text))
}

fn read_at(analysis: &Analysis, pos: FilePosition) -> (String, Vec<Diagnostic>) {
    let inspect = |snapshot: crate::AnalysisSnapshot| {
        let ty = snapshot.inferred_type(pos).unwrap().unwrap();
        let diagnostics = snapshot.diagnostics(pos.file_id).unwrap();
        (ty, diagnostics)
    };
    let checked = inspect(analysis.snapshot());
    assert_eq!(inspect(analysis.interactive_snapshot()), checked);
    checked
}

fn counter(stats: &str, name: &str) -> u64 {
    stats
        .split_whitespace()
        .find_map(|field| {
            let (key, value) = field.split_once('=')?;
            (key == name).then(|| value.parse().unwrap())
        })
        .unwrap()
}

fn assert_warm(analysis: &Analysis, text: &str, expected: (String, Vec<Diagnostic>)) {
    let before = analysis.inference_stats();
    assert_eq!(read(analysis, text), expected);
    let after = analysis.inference_stats();
    let delta = |name| counter(&after, name) - counter(&before, name);
    assert_eq!(
        (delta("file_misses"), delta("expr_misses")),
        (0, 0),
        "{before} -> {after}"
    );
    assert_eq!(delta("file_hits"), 2, "{after}");
    assert!(delta("expr_hits") >= 2, "{after}");
}

#[test]
fn unchanged_scalar_stays_warm_while_its_definition_moves_and_an_alias_changes() {
    let direct = "load('//:lib.bzl', 'value')\nbad = missing\nout = value\n";
    let alias = "load('//:lib.bzl', local = 'other')\nout = local\n";
    let setup = |body| {
        project(&[
            ("//:main.bzl", direct),
            ("//:lib.bzl", body),
            ("//:alias.bzl", alias),
        ])
    };
    let alias_pos = FilePosition {
        file_id: FileId(2),
        ..out(alias)
    };
    let definition = |a: &Analysis| {
        let pos = FilePosition {
            file_id: FileId(0),
            pos: u32::try_from(direct.rfind("value").unwrap() + 1)
                .unwrap()
                .into(),
        };
        a.interactive_snapshot()
            .goto_definition(pos, true)
            .unwrap()
            .unwrap()
    };
    let mut analysis = setup("other = 1\nvalue = True\n");
    let expected = read(&analysis, direct);
    assert!(!expected.1.is_empty());
    let old_alias = read_at(&analysis, alias_pos);
    let old_location = definition(&analysis);

    let changed = "other = 'longer'\nvalue = True\n";
    edit(&mut analysis, &[(1, changed)]);
    let fresh = setup(changed);
    let new_alias = read_at(&fresh, alias_pos);
    assert_ne!(old_alias.0, new_alias.0);
    assert_eq!(read_at(&analysis, alias_pos), new_alias);
    assert_eq!(read(&fresh, direct), expected);
    assert_ne!(definition(&fresh), old_location);
    assert_warm(&analysis, direct, expected);
    assert_eq!(definition(&analysis), definition(&fresh));
}

#[test]
fn aliased_reexport_and_its_importer_retain_only_the_value_they_read() {
    let mut analysis = chain(LEFT, "item = 123\nother = False\n", "");
    // Prime the bridge first so the final reader uses its export summary.
    for snapshot in [analysis.snapshot(), analysis.interactive_snapshot()] {
        assert!(snapshot.diagnostics(FileId(1)).unwrap().is_empty());
    }
    let expected = read(&analysis, REEXPORT);
    edit(&mut analysis, &[(2, "item = 123\nother = 'edited'\n")]);
    assert_warm(&analysis, REEXPORT, expected.clone());
    let before = analysis.inference_stats();
    for snapshot in [analysis.snapshot(), analysis.interactive_snapshot()] {
        assert!(snapshot.diagnostics(FileId(1)).unwrap().is_empty());
    }
    assert_eq!(
        counter(&analysis.inference_stats(), "file_hits"),
        counter(&before, "file_hits") + 2
    );

    // A surviving edge must still invalidate the whole path on the next edit.
    let changed = "item = 'updated'\nother = 'edited'\n";
    edit(&mut analysis, &[(2, changed)]);
    let fresh = read(&chain(LEFT, changed, ""), REEXPORT);
    assert_ne!(fresh.0, expected.0);
    assert_eq!(read(&analysis, REEXPORT), fresh);
}

#[test]
fn duplicate_removed_and_restored_exports_follow_the_last_definition() {
    let mut analysis = setup_lib(Some("value = 1\nother = 2\n")).0;
    let mut previous = read(&analysis, MAIN);
    for body in [
        "value = 1\nvalue = 'shadow'\n",
        "value = 1\nvalue = True\n",
        "other = 2\n",
        "value = False\nother = 2\n",
    ] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup_lib(Some(body)).0, MAIN);
        assert_ne!(fresh, previous, "{body}");
        assert_eq!(read(&analysis, MAIN), fresh, "{body}");
        previous = fresh;
    }
}

#[test]
fn unchanged_function_signature_cannot_mask_changed_body_or_global() {
    let main = "load('//:lib.bzl', 'answer')\nout = answer()\n";
    let setup = |lib| project(&[("//:main.bzl", main), ("//:lib.bzl", lib)]);
    let mut analysis = setup("value = 1\ndef answer():\n    return value\n");
    let mut previous = read(&analysis, main);
    for body in [
        "value = 'changed'\ndef answer():\n    return value\n",
        "value = 'changed'\ndef answer():\n    return False\n",
    ] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup(body), main);
        assert_ne!(previous.0, fresh.0);
        assert_eq!(read(&analysis, main), fresh);
        previous = fresh;
    }
}

#[test]
fn editing_one_function_keeps_callers_of_its_sibling_warm_in_both_writers() {
    let main = "load('//:lib.bzl', 'stable')\nout = stable()\n";
    let client = "load('//:lib.bzl', local = 'other')\nout = local()\ncheck = out + 1\n";
    let setup = |body| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:client.bzl", client),
        ])
    };
    let other = FilePosition {
        file_id: FileId(2),
        ..out(client)
    };
    let original = "def stable():\n    return True\n\ndef other():\n    return 2\n";
    let mut analysis = setup(original);
    let expected = read(&analysis, main);
    let first = read_at(&analysis, other);
    assert!(first.1.is_empty());

    let changed = original.replace("return 2", "return 'wrong'");
    edit(&mut analysis, &[(1, &changed)]);
    let fresh = read_at(&setup(&changed), other);
    assert_ne!(fresh.0, first.0);
    assert!(!fresh.1.is_empty());
    assert_eq!(read_at(&analysis, other), fresh);
    assert_warm(&analysis, main, expected.clone());

    // The retained import must still invalidate on the following edit.
    let next = changed.replace("return True", "return 'new'");
    edit(&mut analysis, &[(1, &next)]);
    let fresh = read(&setup(&next), main);
    assert_ne!(fresh.0, expected.0);
    assert_eq!(read(&analysis, main), fresh);
}

#[test]
fn aliased_function_reexports_follow_helper_bodies_and_captured_constants() {
    let main = "load('//:bridge.bzl', call = 'public')\nout = call()\n";
    let setup = |body| {
        project(&[
            ("//:main.bzl", main),
            ("//:bridge.bzl", "load('//:lib.bzl', public = 'stable')\n"),
            ("//:lib.bzl", body),
        ])
    };
    let source = "VALUE = 1\ndef helper():\n    return VALUE\n\ndef stable():\n    return helper()\n\ndef other():\n    return 2\n";
    let mut analysis = setup(source);
    // Warm both export summaries before either importer looks up its value.
    for snapshot in [analysis.snapshot(), analysis.interactive_snapshot()] {
        for id in [2, 1] {
            snapshot.diagnostics(FileId(id)).unwrap();
        }
    }
    let inspect = |a: &Analysis| (read(a, main), a.snapshot().diagnostics(FileId(2)).unwrap());
    let mut previous = inspect(&analysis);
    let edited = source.replace("return 2", "return False");
    edit(&mut analysis, &[(2, &edited)]);
    assert_warm(&analysis, main, previous.0.clone());

    let global = edited.replace("VALUE = 1", "VALUE = 'changed'");
    let helper = global.replace("return VALUE", "return False");
    let signature = helper.replace("def helper():", "def helper(required):");
    for body in [&global, &helper, &signature] {
        edit(&mut analysis, &[(2, body)]);
        let expected = inspect(&setup(body));
        assert_ne!(previous, expected, "{body}");
        assert_eq!(inspect(&analysis), expected);
        previous = expected;
    }
}

#[test]
fn unchanged_identity_keeps_its_specialized_caller_until_local_evidence_changes() {
    let main = "load('//:lib.bzl', 'identity')\nout = identity(123)\n";
    let body = "def identity(x):\n    return x\ndef other():\n    return 0\n";
    let setup = |body| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut analysis = setup(body);
    let expected = read(&analysis, main);
    let changed = body.replace("return 0", "return 2");
    edit(&mut analysis, &[(1, &changed)]);
    assert_warm(&analysis, main, expected);
    for next in [
        body.replace("return 0", "return identity('changed')"),
        body.replace("return x", "return False"),
        body.replace("identity(x)", "identity(x, y)"),
    ] {
        edit(&mut analysis, &[(1, &next)]);
        let fresh = project(&[("//:main.bzl", main), ("//:lib.bzl", &next)]);
        assert_eq!(read(&analysis, main), read(&fresh, main));
    }
}

#[test]
fn unchanged_control_flow_keeps_readers_until_a_captured_value_changes() {
    let main = "load('//:lib.bzl', 'pick')\nout = pick(True)\ncheck = out + 1\n";
    let source = "\
VALUE = 1
def pick(flag):
    fallback = VALUE
    for item in [VALUE]:
        if flag:
            return item
        else:
            return fallback
    return fallback

def other():
    return False
";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut analysis = setup(source);
    let original = read(&analysis, main);
    let edited = source.replace("return False", "return 42");
    edit(&mut analysis, &[(1, &edited)]);
    assert_warm(&analysis, main, original.clone());

    let changed = edited.replace("VALUE = 1", "VALUE = 'changed'");
    let restored = changed
        .replace("return item", "return 0")
        .replace("return fallback", "return 0");
    let mut previous = original;
    for body in [&changed, &restored] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup(body), main);
        assert_ne!(fresh, previous, "{body}");
        assert_eq!(read(&analysis, main), fresh);
        previous = fresh;
    }
}

#[test]
fn recursive_callers_survive_sibling_edits_but_follow_the_entire_cycle() {
    let main = "load('//:lib.bzl', 'first')\nout = first(2)\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    for cycle in [
        "def first(n):\n    if n:\n        return first(n - 1)\n    return 1\n",
        "def first(n):\n    return second(n)\n\ndef second(n):\n    if n:\n        return first(n - 1)\n    return 1\n",
    ] {
        let source = format!("{cycle}\ndef other():\n    return False\n");
        let mut analysis = setup(&source);
        let original = read(&analysis, main);
        let edited = source.replace("return False", "return True");
        edit(&mut analysis, &[(1, &edited)]);
        assert_warm(&analysis, main, original.clone());

        // In the mutual case first's text and the calls into second never change.
        let changed = edited.replace("return 1", "return 'changed'");
        let broken = changed.replace("return first(n - 1)", "return 'changed'");
        let mut previous = original;
        for body in [&changed, &broken, &source] {
            edit(&mut analysis, &[(1, body)]);
            let fresh = read(&setup(body), main);
            assert_ne!(fresh, previous, "{body}");
            assert_eq!(read(&analysis, main), fresh);
            previous = fresh;
        }
    }
}

#[test]
fn same_file_caller_evidence_survives_unrelated_edits_and_tracks_argument_sources() {
    let main = "load('//:lib.bzl', 'identity')\nout = identity(42)\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let evidence = |analysis: &Analysis, body: &str| {
        let position = FilePosition {
            file_id: FileId(1),
            pos: u32::try_from(body.find("return value").unwrap() + 8)
                .unwrap()
                .into(),
        };
        let inspect = |snapshot: crate::AnalysisSnapshot| {
            let info = snapshot.explain_type(position).unwrap().unwrap();
            (info.inferred_type, info.evidence, info.unknown_reason)
        };
        let primary = inspect(analysis.snapshot());
        assert_eq!(inspect(analysis.interactive_snapshot()), primary);
        primary
    };
    for caller in [
        "sample = identity(SEED)",
        "def sample():\n    return identity(value=SEED)",
    ] {
        let source = format!(
            "SEED = 7\ndef identity(value):\n    return value\n\n{caller}\n\ndef other():\n    return False\n"
        );
        let mut analysis = setup(&source);
        let original = read(&analysis, main);
        let mut previous = evidence(&analysis, &source);
        assert!(
            previous
                .1
                .iter()
                .any(|e| e.contains("caller") && e.contains("int"))
        );
        let edited = source.replace("return False", "return True");
        edit(&mut analysis, &[(1, &edited)]);
        assert_warm(&analysis, main, original);
        assert_eq!(evidence(&analysis, &edited), previous);

        // The call expression itself is unchanged in the first edit.
        let changed = edited.replace("SEED = 7", "SEED = 'changed'");
        let literal = edited.replace("SEED)", "False)");
        let removed = edited.replace(caller, "");
        for body in [&changed, &literal, &removed, &source] {
            edit(&mut analysis, &[(1, body)]);
            let fresh = setup(body);
            assert_eq!(read(&analysis, main), read(&fresh, main));
            let expected = evidence(&fresh, body);
            assert_ne!(expected, previous, "{body}");
            assert_eq!(evidence(&analysis, body), expected);
            previous = expected;
        }
    }
}

#[test]
fn imported_dependencies_survive_lazy_reads_and_track_rewiring() {
    let main = "load('//:lib.bzl', 'projected')\nout = projected()\ncheck = out + 1\n";
    let lib = "load('//:cfg.bzl', local = 'answer')\ndef projected():\n    return local\n\ndef spare():\n    return False\n";
    let setup = |body: &str, cfg: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:cfg.bzl", cfg),
            ("//:next.bzl", "answer = 'moved'\nother = True\n"),
        ])
    };
    let mut analysis = setup(lib, "answer = 1\n");
    let expected = read(&analysis, main);
    let edited = lib.replace("return False", "return 2");
    edit(&mut analysis, &[(1, &edited)]);
    // Neither writer checks lib.bzl itself before the following change.
    assert_warm(&analysis, main, expected.clone());
    let cfg = "answer = 'changed'\n";
    edit(&mut analysis, &[(2, cfg)]);
    let fresh = read(&setup(&edited, cfg), main);
    assert_ne!(fresh, expected);
    assert_eq!(read(&analysis, main), fresh);
    let moved = edited.replace("cfg.bzl", "next.bzl");
    edit(&mut analysis, &[(1, &moved)]);
    let fresh = read(&setup(&moved, cfg), main);
    assert_eq!(read(&analysis, main), fresh);
    edit(&mut analysis, &[(2, "answer = 2\n")]);
    assert_warm(&analysis, main, fresh);
    let renamed = moved.replace("'answer'", "'other'");
    edit(&mut analysis, &[(1, &renamed)]);
    assert_eq!(read(&analysis, main), read(&setup(&renamed, cfg), main));
}

#[test]
fn imported_helper_changes_only_reach_its_transitive_consumers() {
    let main = "load('//:api.bzl', 'independent')\nout = independent()\n";
    let client = "load('//:api.bzl', 'compute')\nout = compute()\ncheck = out + 1\n";
    let api = "load('//:defs.bzl', alias = 'helper')\ndef compute():\n    return alias()\n\ndef independent():\n    return True\n";
    let defs = "def helper():\n    return 7\n";
    let setup = |api: &str, defs: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:api.bzl", api),
            ("//:defs.bzl", defs),
            ("//:client.bzl", client),
        ])
    };
    let pos = FilePosition {
        file_id: FileId(3),
        ..out(client)
    };
    for batch in [false, true] {
        let mut analysis = setup(api, defs);
        let stable = read(&analysis, main);
        let prior = read_at(&analysis, pos);
        let edited = defs.replace('7', "'oops'");
        let body = format!("# shift all locations\n{api}");
        if batch {
            edit(&mut analysis, &[(2, &edited), (1, &body)]);
        } else {
            edit(&mut analysis, &[(2, &edited)]);
        }
        let fresh = read_at(&setup(if batch { &body } else { api }, &edited), pos);
        assert_ne!(fresh, prior);
        assert_eq!(read_at(&analysis, pos), fresh);
        assert_warm(&analysis, main, stable.clone());
        edit(&mut analysis, &[(2, defs)]);
        assert_eq!(read_at(&analysis, pos), prior);
        assert_warm(&analysis, main, stable);
    }
}

#[test]
fn imported_aliases_distinguish_two_dependencies_and_keep_their_edges() {
    let main = "load('//:api.bzl', 'keep')\nout = keep()\n";
    let client = "load('//:api.bzl', 'change')\nout = change()\n";
    let api = "load('//:left.bzl', x = 'value')\nload('//:right.bzl', y = 'value')\ndef keep():\n    return x\n\ndef change():\n    return y\n";
    let setup = |left: &str, right: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:api.bzl", api),
            ("//:left.bzl", left),
            ("//:right.bzl", right),
            ("//:client.bzl", client),
        ])
    };
    let mut analysis = setup("value = 1\n", "value = 'a'\n");
    let stable = read(&analysis, main);
    let pos = FilePosition {
        file_id: FileId(4),
        ..out(client)
    };
    let previous = read_at(&analysis, pos);
    edit(&mut analysis, &[(3, "value = False\n")]);
    let fresh = read_at(&setup("value = 1\n", "value = False\n"), pos);
    assert_ne!(fresh, previous);
    assert_eq!(read_at(&analysis, pos), fresh);
    assert_warm(&analysis, main, stable.clone());
    edit(&mut analysis, &[(2, "value = 'new'\n")]);
    let fresh = read(&setup("value = 'new'\n", "value = False\n"), main);
    assert_ne!(fresh, stable);
    assert_eq!(read(&analysis, main), fresh);
}

#[test]
fn opaque_imported_constructors_refresh_navigation_after_expression_ids_shift() {
    let main = "load('//:lib.bzl', 'build')\nout = build()\nfield = out.key\n";
    let lib = "load('//:alias.bzl', 'make')\ndef build():\n    return make(key = 42)\n";
    let setup = |body: &str| {
        let mut a = project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:alias.bzl", "make = struct\n"),
        ]);
        a.set_builtin_defs(
            pesto_test_util::make_test_builtins(vec!["struct"], Vec::<(&str, &str)>::new(), vec![]),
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
        let links = a.snapshot().goto_definition(pos, false).unwrap().unwrap();
        assert!(matches!(
            links.as_slice(),
            [crate::LocationLink::Local {
                target_file_id: FileId(1),
                ..
            }]
        ));
        assert_eq!(
            a.interactive_snapshot()
                .goto_definition(pos, false)
                .unwrap(),
            Some(links.clone())
        );
        links
    };
    let mut a = setup(lib);
    let before = inspect(&a);
    let shifted = lib.replace("def build", "prefix = [1,2,3]\ndef build");
    edit(&mut a, &[(1, &shifted)]);
    let fresh = inspect(&setup(&shifted));
    assert_ne!(before, fresh);
    assert_eq!(inspect(&a), fresh);
}

#[test]
fn builtin_calls_survive_unrelated_edits_until_shadowed() {
    let main = "load('//:lib.bzl', 'size')\nout = size()\n";
    let lib = "def size():\n    items = [1, 2]\n    for i in range(len(items)):\n        pass\n    return len(items)\n";
    let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut a = setup(lib);
    let before = read(&a, main);
    let shifted = format!("other = 3\n{lib}");
    edit(&mut a, &[(1, &shifted)]);
    assert_warm(&a, main, before.clone());
    let shadowed = format!("{lib}\ndef len(x):\n    return 'shadow'\n");
    edit(&mut a, &[(1, &shadowed)]);
    let fresh = read(&setup(&shadowed), main);
    assert_ne!(before, fresh);
    assert_eq!(read(&a, main), fresh);
    edit(&mut a, &[(1, lib)]);
    assert_eq!(read(&a, main), before);
}

#[test]
fn reexported_functions_follow_the_remote_symbol_across_wrapper_edits() {
    let main = "load('//:lib.bzl', 'wrapped')\nout = wrapped()\n";
    let lib = "load('//:defs.bzl', wrapped = 'answer')\ndef sibling():\n    return 7\n";
    let defs = "def answer():\n    return 3\n";
    let setup = |body: &str, remote: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:defs.bzl", remote),
        ])
    };
    let mut a = setup(lib, defs);
    let prior = read(&a, main);
    let edited = lib.replace('7', "0");
    edit(&mut a, &[(1, &edited)]);
    assert_warm(&a, main, prior.clone());
    let new = defs.replace('3', "'different'");
    edit(&mut a, &[(2, &new)]);
    let fresh = read(&setup(&edited, &new), main);
    assert_ne!(prior, fresh);
    assert_eq!(read(&a, main), fresh);
}

#[test]
fn imported_argument_evidence_follows_the_entire_recursive_component() {
    let main = "load('//:lib.bzl', 'pick')\nout = pick(1)\n";
    let lib = "load('//:cfg.bzl', seed = 'VALUE')\ndef pick(value):\n    if value:\n        return pick(value)\n    return value\n\ndef sample():\n    return pick(value=seed)\n";
    let setup = |body: &str, cfg: &str| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:cfg.bzl", cfg),
        ])
    };
    let original = "VALUE = 1\n";
    let mut a = setup(lib, original);
    let before = read(&a, main);
    let edited = format!("{lib}extra = 1\n");
    edit(&mut a, &[(1, &edited)]);
    assert_warm(&a, main, before);
    let evidence = |a: &Analysis, text: &str| {
        let pos = FilePosition {
            file_id: FileId(1),
            pos: u32::try_from(text.find("return value").unwrap() + 8)
                .unwrap()
                .into(),
        };
        let explain = |s: crate::AnalysisSnapshot| s.explain_type(pos).unwrap().unwrap().evidence;
        let result = explain(a.snapshot());
        assert_eq!(result, explain(a.interactive_snapshot()));
        result
    };
    let initial = evidence(&a, &edited);
    for (body, config) in [
        (&edited, "VALUE = 'changed'\n"),
        (&lib.replace("value=seed", "value=False"), original),
    ] {
        edit(&mut a, &[(1, body), (2, config)]);
        let fresh = setup(body, config);
        assert_eq!(read(&a, main), read(&fresh, main));
        let expected = evidence(&fresh, body);
        assert_ne!(initial, expected);
        assert_eq!(evidence(&a, body), expected);
    }
}

#[test]
fn unbound_loop_inputs_report_the_source_in_either_check_order() {
    let main = "load('//:lib.bzl', 'pick')\nout = pick()\n";
    for input in ["missing", "item"] {
        let body = format!(
            "def pick():\n    for item in [{input}]:\n        return item\n    return None\n"
        );
        let setup = |body: &str| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
        let inspect = |a: &Analysis, source: &str, client_first: bool| {
            if client_first {
                let _ = read(a, main);
            }
            let errors = a.snapshot().diagnostics(FileId(1)).unwrap();
            assert_eq!(
                a.interactive_snapshot().diagnostics(FileId(1)).unwrap(),
                errors
            );
            assert_eq!(errors.len(), 1, "{source} {errors:?}");
            assert_eq!(errors[0].message, format!("\"{input}\" is not defined"));
            assert_eq!(
                usize::from(errors[0].range.range.start()),
                source.find('[').unwrap() + 1
            );
            (errors, read(a, main))
        };
        let shifted = format!("other = 1\n{body}");
        let mut a = setup(&body);
        let first = inspect(&a, &body, false);
        assert_eq!(inspect(&setup(&body), &body, true), first);
        edit(&mut a, &[(1, &shifted)]);
        assert_eq!(
            inspect(&a, &shifted, false),
            inspect(&setup(&shifted), &shifted, true)
        );
    }
}

#[test]
fn changing_one_literal_return_reuses_sibling_bodies_in_the_edited_module() {
    use std::fmt::Write;
    let mut body = String::new();
    for index in 0..50 {
        writeln!(body, "def f{index}():\n    return {index}").unwrap();
    }
    body.push_str("out = f20() + 1\n");
    let setup = |text| project(&[("//:lib.bzl", text)]);
    let mut analysis = setup(&body);
    let previous = read(&analysis, &body);
    let edited = body.replace("return 20", "return 'changed'");
    let before = counter(&analysis.inference_stats(), "expr_misses");
    edit(&mut analysis, &[(0, &edited)]);
    let result = read(&analysis, &edited);
    let misses = counter(&analysis.inference_stats(), "expr_misses") - before;
    assert_ne!(previous, result);
    assert_eq!(result, read(&setup(&edited), &edited));
    assert!(misses < 30, "recomputed {misses} expressions");
}

#[test]
fn lazy_calls_refresh_function_metadata_after_moving_and_replacing_a_definition() {
    let main = "load('//:lib.bzl', 'lookup')\nout = lookup(1)\n";
    let setup = |body| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let pos = |needle| FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(main.rfind(needle).unwrap() + 1)
            .unwrap()
            .into(),
    };
    let inspect = |analysis: &Analysis| {
        // No diagnostics query should be needed to refresh a lazy import.
        let snapshot = analysis.interactive_snapshot();
        (
            snapshot.inferred_type(out(main)).unwrap().unwrap(),
            snapshot
                .hover(pos("lookup("))
                .unwrap()
                .unwrap()
                .contents
                .value,
            snapshot.signature_help(pos("(1")).unwrap().unwrap(),
            snapshot
                .goto_definition(pos("lookup("), true)
                .unwrap()
                .unwrap(),
        )
    };
    let mut analysis = setup("def lookup(old):\n    return 1\n");
    let mut previous = inspect(&analysis);
    for body in [
        "def first():\n    return 'decoy'\n\ndef lookup(old):\n    return 1\n",
        "def lookup(new):\n    return 'changed'\n",
        "def lookup(new, required):\n    return False\n",
    ] {
        edit(&mut analysis, &[(1, body)]);
        let expected = inspect(&setup(body));
        assert_ne!(previous, expected);
        assert_eq!(inspect(&analysis), expected);
        previous = expected;
    }
}

#[test]
fn retaining_a_constant_cannot_hide_a_new_import_cycle() {
    let main = "load('//:lib.bzl', 'value')\nout = value\n";
    let setup = |body| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    for edited in [
        "load('//:main.bzl', 'out')\nvalue = 1\n",
        "def f():\n    load('//:main.bzl', 'out')\nvalue = 1\n",
    ] {
        let mut analysis = setup("value = 1\n");
        assert!(read(&analysis, main).1.is_empty());
        edit(&mut analysis, &[(1, edited)]);
        let fresh = setup(edited);
        for (warm, cold) in [
            (analysis.snapshot(), fresh.snapshot()),
            (
                analysis.interactive_snapshot(),
                fresh.interactive_snapshot(),
            ),
        ] {
            let expected = cold.diagnostics(FileId(1)).unwrap();
            assert!(
                expected
                    .iter()
                    .any(|d| d.message.contains("circular import"))
            );
            assert_eq!(warm.diagnostics(FileId(1)).unwrap(), expected);
            assert_eq!(
                warm.diagnostics(FileId(0)).unwrap(),
                cold.diagnostics(FileId(0)).unwrap()
            );
        }
    }
}

#[test]
fn consecutive_edits_before_either_writer_runs_keep_all_invalidations() {
    let main = "load('//:lib.bzl', 'value')\nout = value\n";
    let setup = |body| {
        project(&[
            ("//:main.bzl", main),
            ("//:lib.bzl", body),
            ("//:other.bzl", ""),
        ])
    };
    let mut analysis = setup("value = 1\n");
    let first = read(&analysis, main);
    edit(&mut analysis, &[(1, "value = 2\n")]);
    edit(&mut analysis, &[(2, "other = 3\n")]);
    let fresh = read(&setup("value = 2\n"), main);
    assert_ne!(first, fresh);
    assert_eq!(read(&analysis, main), fresh);
    edit(&mut analysis, &[(1, "value = False\n")]);
    edit(&mut analysis, &[(1, "value = 2\nadded = True\n")]);
    assert_warm(&analysis, main, fresh);
}

#[test]
fn identical_updates_do_not_discard_checked_results() {
    let text = "def f(arg):\n    return [arg]\n\nout = f(1)\n";
    let mut analysis = project(&[("//:main.bzl", text)]);
    let expected = read(&analysis, text);
    edit(&mut analysis, &[(0, text)]);
    assert_warm(&analysis, text, expected);
}

#[test]
fn a_local_edit_reuses_unchanged_literal_bindings_but_rechecks_their_uses() {
    use std::fmt::Write;
    let mut text = String::new();
    for i in 0..50 {
        writeln!(text, "v{i} = {i}").unwrap();
    }
    text.push_str("out = v20 + 1\n");
    let mut analysis = project(&[("//:main.bzl", &text)]);
    let first = read(&analysis, &text);
    let changed = format!("prefix = True\n{}", text.replace("v20 = 20", "v20 = 'bad'"));
    let before = counter(&analysis.inference_stats(), "expr_misses");
    edit(&mut analysis, &[(0, &changed)]);
    let actual = read(&analysis, &changed);
    let misses = counter(&analysis.inference_stats(), "expr_misses") - before;
    assert_ne!(first, actual);
    assert_eq!(
        actual,
        read(&project(&[("//:main.bzl", &changed)]), &changed)
    );
    // Both writers can reuse the 49 other bindings despite shifted IDs.
    assert!(misses < 40, "recomputed {misses} expressions");
}

#[test]
fn mixed_imports_and_type_comments_invalidate_cached_users() {
    let main = "load('//:lib.bzl', 'same', renamed = 'other')\nout = (same, renamed)\n";
    let setup = |body| project(&[("//:main.bzl", main), ("//:lib.bzl", body)]);
    let mut analysis = setup("same = 1\nother = True\n");
    let mut previous = read(&analysis, main);
    for body in [
        "same = 1\nother = False\n",
        "same = 1  # type: int\nother = False\n",
        "same = 1\nother = 'new'\n",
        "same = 1\nother, rest = (123, False)\n",
    ] {
        edit(&mut analysis, &[(1, body)]);
        let fresh = read(&setup(body), main);
        assert_ne!(previous.0, fresh.0, "{body}");
        assert_eq!(read(&analysis, main), fresh);
        previous = fresh;
    }
}

#[test]
fn independent_import_tree_stays_warm_in_both_writers() {
    let text = "load('//:lib.bzl', 'value')\nbad = missing\nout = value\n";
    let mut analysis = project(&[
        ("//:main.bzl", text),
        ("//:lib.bzl", "value = 1\n"),
        ("//:other.bzl", "x = False\n"),
    ]);
    let expected = read(&analysis, text);
    assert!(!expected.1.is_empty());
    edit(&mut analysis, &[(2, "x = 'changed'\n")]);
    assert_warm(&analysis, text, expected);
}

const REEXPORT: &str = "load('//:bridge.bzl', 'value')\nout = value\n";
const LEFT: &str = "load('//:left.bzl', value = 'item')\n";
const RIGHT: &str = "load('//:right.bzl', value = 'item')\n";

fn chain(bridge: &str, left: &str, right: &str) -> Analysis {
    project(&[
        ("//:main.bzl", REEXPORT),
        ("//:bridge.bzl", bridge),
        ("//:left.bzl", left),
        ("//:right.bzl", right),
    ])
}

#[test]
fn editing_one_consumer_keeps_its_sibling_and_shared_library_warm() {
    let sibling = "load('//:lib.bzl', 'value')\ncopy = value\n";
    let mut analysis = project(&[
        ("//:main.bzl", MAIN),
        ("//:lib.bzl", "value = 1\n"),
        ("//:sibling.bzl", sibling),
    ]);
    let expected = read(&analysis, MAIN);
    for id in [1, 2] {
        analysis.snapshot().diagnostics(FileId(id)).unwrap();
    }
    edit(&mut analysis, &[(2, "copy = 2\n")]);
    assert_warm(&analysis, MAIN, expected);
    let before = analysis.inference_stats();
    analysis.snapshot().diagnostics(FileId(1)).unwrap();
    let after = analysis.inference_stats();
    assert_eq!(
        counter(&after, "file_hits"),
        counter(&before, "file_hits") + 1
    );
}

#[test]
fn previously_unresolved_load_is_retried_after_an_edit() {
    let (mut analysis, loader) = create(&[
        (APIContext::Bzl, MAIN),
        (APIContext::Bzl, "value = 42\n"),
        (APIContext::Bzl, ""),
    ]);
    let previous = read(&analysis, MAIN);
    bind(&loader, "//:lib.bzl", FileId(1));
    edit(&mut analysis, &[(2, "x = 0\n")]);
    let resolved = read(&analysis, MAIN);
    assert_ne!(resolved.0, previous.0);
    assert_eq!(resolved, read(&setup_lib(Some("value = 42\n")).0, MAIN));
}

#[test]
fn module_call_tracks_repository_rule_without_an_explicit_load() {
    let text = "out = use_repo_rule('//:defs.bzl', 'my_rule')\n";
    let setup = |body| {
        let (mut analysis, loader) = create(&[(APIContext::Module, text), (APIContext::Bzl, body)]);
        bind(&loader, "//:defs.bzl", FileId(1));
        analysis.set_builtin_defs(
            pesto_test_util::make_test_builtins(
                vec!["use_repo_rule", "repository_rule"],
                Vec::<(&str, &str)>::new(),
                vec![],
            ),
            Default::default(),
        );
        analysis
    };
    let mut analysis = setup("my_rule = repository_rule(implementation = None)\n");
    let previous = read(&analysis, text);
    let body = "my_rule = 1\n";
    edit(&mut analysis, &[(1, body)]);
    let expected = read(&setup(body), text);
    assert_ne!(previous.0, expected.0);
    assert_eq!(read(&analysis, text), expected);
}

#[test]
fn changed_callers_release_their_imported_function_specializations() {
    let lib = format!(
        "def identity(arg):\n    # {}\n    return arg\n",
        "x".repeat(66 * 1024)
    );
    let main = "load('//:lib.bzl', 'identity')\nout = identity((1,))\n";
    let changed = "load('//:lib.bzl', 'identity')\nout = identity((1, 2))\n";
    let setup = |text| project(&[("//:main.bzl", text), ("//:lib.bzl", &lib)]);
    let mut analysis = setup(main);
    let original = read(&analysis, main);
    edit(&mut analysis, &[(0, changed)]);
    let expected = read(&setup(changed), changed);
    assert_ne!(expected.0, original.0);
    assert_eq!(read(&analysis, changed), expected);
    assert_eq!(counter(&analysis.inference_stats(), "budget_fallbacks"), 0);
}

#[test]
fn unchanged_specialized_body_keeps_reservations_in_both_writers() {
    let main = "load('//:lib.bzl', 'identity')\nout = identity((1,))\nother = identity((1, 2))\n";
    let source = format!(
        "def identity(arg):\n    # {}\n    return arg\n\ndef unrelated():\n    return 1\n",
        "x".repeat(66 * 1024)
    );
    let mut analysis = project(&[("//:main.bzl", main), ("//:lib.bzl", &source)]);
    let first = out(main);
    let second = FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(main.find("other").unwrap()).unwrap().into(),
    };
    let concrete = analysis.snapshot().inferred_type(first).unwrap().unwrap();
    edit(
        &mut analysis,
        &[(1, &source.replace("return 1", "return 2"))],
    );
    let fallback = analysis
        .interactive_snapshot()
        .inferred_type(second)
        .unwrap()
        .unwrap();
    assert_eq!(counter(&analysis.inference_stats(), "budget_fallbacks"), 1);
    assert_eq!(
        analysis
            .interactive_snapshot()
            .inferred_type(first)
            .unwrap()
            .unwrap(),
        concrete
    );
    edit(&mut analysis, &[(1, &source)]);
    assert_eq!(
        analysis.snapshot().inferred_type(second).unwrap().unwrap(),
        fallback
    );
    // The old caller-owned shape must still be released on a later caller edit.
    let changed = "load('//:lib.bzl', 'identity')\nout = identity((1, 2))\n";
    edit(&mut analysis, &[(0, changed)]);
    assert_eq!(
        read(&analysis, changed),
        read(
            &project(&[("//:main.bzl", changed), ("//:lib.bzl", &source)]),
            changed
        )
    );
}

#[test]
fn surviving_specializations_keep_a_shared_budget_across_writers() {
    let main = format!(
        "def identity(arg):\n    # {}\n    return arg\n\nout = identity((1,))\nother = identity((1, 2))\n",
        "x".repeat(66 * 1024)
    );
    let mut analysis = project(&[("//:main.bzl", &main), ("//:edit.bzl", "")]);
    let ty = |pos| FilePosition {
        file_id: FileId(0),
        pos: u32::try_from(pos).unwrap().into(),
    };
    let first = out(&main);
    let second = ty(main.find("other").unwrap());
    analysis.snapshot().inferred_type(first).unwrap().unwrap();
    assert_eq!(counter(&analysis.inference_stats(), "budget_fallbacks"), 0);
    edit(&mut analysis, &[(1, "x = 0\n")]);
    let fallback = analysis
        .interactive_snapshot()
        .inferred_type(second)
        .unwrap()
        .unwrap();
    assert_eq!(counter(&analysis.inference_stats(), "budget_fallbacks"), 1);
    assert_eq!(
        analysis.snapshot().inferred_type(second).unwrap().unwrap(),
        fallback
    );
}

#[test]
fn breaking_a_cycle_clears_diagnostics_on_the_whole_path() {
    let cycle = "load('//:bridge.bzl', 'value')\nitem = value\n";
    let mut analysis = chain(LEFT, cycle, "");
    let expected = read(&analysis, REEXPORT);
    assert!(
        expected
            .1
            .iter()
            .any(|d| d.message.contains("circular import"))
    );
    edit(&mut analysis, &[(3, "other = 1\n")]);
    // The full path is diagnostic evidence. Recompute it when edits can
    // introduce another entry point into the same cycle.
    assert_eq!(read(&analysis, REEXPORT), expected);
    edit(&mut analysis, &[(2, "item = 42\n")]);
    let cold = chain(LEFT, "item = 42\n", "other = 1\n");
    assert_eq!(read(&analysis, REEXPORT), read(&cold, REEXPORT));
    for id in [1, 2] {
        assert_eq!(
            analysis.snapshot().diagnostics(FileId(id)).unwrap(),
            cold.snapshot().diagnostics(FileId(id)).unwrap()
        );
    }
}

#[test]
fn cached_builtin_and_imported_function_handles_survive_unrelated_edits() {
    for (text, lib) in [
        ("out = glob\n", ""),
        ("out = len\n", ""),
        (
            "load('//:lib.bzl', 'fn')\nout = fn\n",
            "def fn(x):\n    return x\n",
        ),
    ] {
        let mut analysis = project(&[
            ("//:main.bzl", text),
            ("//:lib.bzl", lib),
            ("//:edit.bzl", ""),
        ]);
        if lib.is_empty() {
            analysis.set_builtin_defs(
                pesto_test_util::make_test_builtins(
                    vec!["glob"],
                    Vec::<(&str, &str)>::new(),
                    vec![],
                ),
                Default::default(),
            );
        }
        let expected = read(&analysis, text);
        assert_ne!(expected.0, "Unknown");
        for value in ["x = 0\n", "x = 2\n"] {
            edit(&mut analysis, &[(2, value)]);
            assert_warm(&analysis, text, expected.clone());
        }
    }
}

#[test]
fn a_new_import_into_a_warm_cycle_matches_checking_the_importer_first() {
    let cycle = "load('//:bridge.bzl', 'value')\nitem = value\n";
    let mut analysis = project(&[
        ("//:main.bzl", ""),
        ("//:bridge.bzl", LEFT),
        ("//:left.bzl", cycle),
    ]);
    assert!(
        !analysis
            .snapshot()
            .diagnostics(FileId(1))
            .unwrap()
            .is_empty()
    );
    edit(&mut analysis, &[(0, REEXPORT)]);
    let cold = chain(LEFT, cycle, "");
    assert_eq!(read(&analysis, REEXPORT), read(&cold, REEXPORT));
}

#[test]
fn reexport_rewiring_invalidates_importers_and_detaches_old_source() {
    let mut analysis = chain(LEFT, "item = 1\n", "item = 'other'\n");
    let original = read(&analysis, REEXPORT);
    edit(&mut analysis, &[(1, RIGHT)]);
    let rewired = read(&analysis, REEXPORT);
    assert_ne!(original.0, rewired.0);
    assert_eq!(
        rewired,
        read(&chain(RIGHT, "item = 1\n", "item = 'other'\n"), REEXPORT)
    );

    // The bridge now reads only right.bzl. Changing left must leave both
    // main.bzl memos intact, and changing right must reach both of them.
    edit(&mut analysis, &[(2, "item = 2\n")]);
    assert_warm(&analysis, REEXPORT, rewired);
    edit(&mut analysis, &[(3, "item = True\n")]);
    assert_eq!(
        read(&analysis, REEXPORT),
        read(&chain(RIGHT, "item = 2\n", "item = True\n"), REEXPORT)
    );
}

#[test]
fn lazy_editor_imports_follow_transitive_edits_without_a_file_check() {
    let mut analysis = chain(LEFT, "item = 1\n", "");
    let ty = |a: &Analysis| {
        a.interactive_snapshot()
            .inferred_type(out(REEXPORT))
            .unwrap()
            .unwrap()
    };
    let original = ty(&analysis);
    for body in ["item = 'updated'\n", "renamed = 2\n", "item = False\n"] {
        edit(&mut analysis, &[(2, body)]);
        let actual = ty(&analysis);
        assert_ne!(actual, original);
        assert_eq!(actual, ty(&chain(LEFT, body, "")));
    }
}

#[test]
fn one_change_batch_invalidates_both_dependency_paths() {
    let text = "load('//:one.bzl', 'one')\nload('//:two.bzl', 'two')\nout = (one, two)\n";
    let setup = |one, two| {
        project(&[
            ("//:main.bzl", text),
            ("//:one.bzl", one),
            ("//:two.bzl", two),
        ])
    };
    let mut analysis = setup("one = 1\n", "two = 2\n");
    let initial = read(&analysis, text);
    for (one, two) in [
        ("one = True\n", "two = 'new'\n"),
        ("hidden = 1\n", "hidden = 2\n"),
        ("one = 3\n", "two = 4\n"),
    ] {
        edit(&mut analysis, &[(2, two), (1, one)]);
        let expected = read(&setup(one, two), text);
        assert_ne!(initial, expected);
        assert_eq!(read(&analysis, text), expected);
    }
}

#[test]
fn build_reads_follow_changes_through_an_implicit_prelude() {
    let text = "out = exported\n";
    let setup = |prelude, body| {
        let (mut analysis, loader) = create(&[
            (APIContext::Build, text),
            (APIContext::Prelude, prelude),
            (APIContext::Bzl, body),
        ]);
        bind(&loader, "//:lib.bzl", FileId(2));
        analysis.set_bazel_prelude_file(FileId(1));
        analysis
    };
    let prelude = "load('//:lib.bzl', 'value')\nexported = value\n";
    let mut analysis = setup(prelude, "value = 1\n");
    let original = read(&analysis, text);
    let body = "value = 'new'\n";
    edit(&mut analysis, &[(2, body)]);
    let via_import = read(&analysis, text);
    assert_ne!(original.0, via_import.0);
    assert_eq!(via_import, read(&setup(prelude, body), text));
    let replacement = "exported = False\n";
    edit(&mut analysis, &[(1, replacement)]);
    assert_eq!(read(&analysis, text), read(&setup(replacement, body), text));
}
