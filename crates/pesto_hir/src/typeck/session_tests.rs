use std::panic::AssertUnwindSafe;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::FileInfo;

use super::Cancelled;
use super::session::TypecheckCancelled;
use crate::test_database::TestDatabaseBuilder;

#[test]
fn cached_def_and_lambda_metadata_survive_unrelated_edits() {
    let mut db = TestDatabaseBuilder::default().build();
    let info = FileInfo {
        api_context: APIContext::Bzl,
        is_external: false,
    };
    let file = db.create_file(
        FileId(0),
        info.clone(),
        "def identity(x):\n    return x\n\npair = lambda x, y: (x, y)\n".into(),
    );
    db.create_file(FileId(1), info, String::new());
    let exports = db.gcx.with_tcx(&db, |tcx| {
        assert!(tcx.diagnostics_for_file(file).is_empty());
        tcx.cx.memo.files[&file].exports.clone().unwrap()
    });

    // A cached type can be displayed before any query has visited the
    // defining module in this revision. Exercise both handles independently.
    for (symbol, name, arity) in [("identity", "identity", 1), ("pair", "lambda", 2)] {
        db.update_file(FileId(1), format!("value = {arity}\n"));
        let super::TyKind::Function(def) = exports[&crate::Name::from_str(symbol)].kind() else {
            panic!("expected function export {symbol}");
        };
        let func = def.func();
        assert_eq!(func.name(&db).as_str(), name);
        assert_eq!(func.params(&db).len(), arity);
        assert_eq!(func.syntax_node_ptr(&db).file, file);
    }
}

#[test]
fn unchanged_body_remaps_literals_and_parameter_evidence_after_a_shift() {
    let mut db = TestDatabaseBuilder::default().build();
    let body = "def choose(x):\n    if x:\n        return 12\n    return 3\nsample = choose(7)\n";
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        body.into(),
    );
    db.gcx.with_tcx(&db, |tcx| {
        tcx.diagnostics_for_file(file);
    });
    let old = std::sync::Arc::clone(&db.gcx);
    let guard = old.cancel();
    db.update_file(FileId(0), format!("prefix = 0\n{body}"));
    db.gcx = guard.next_revision_after_edits(&[file], None).into();
    drop(guard);
    db.gcx.with_tcx(&db, |tcx| {
        let m = crate::module(tcx.db, file);
        let (param, _) = m.params.iter().next().unwrap();
        let cached = tcx.cx.memo.file(file);
        assert_eq!(cached.type_of_param.get(&param), Some(&super::Ty::int()));
        assert!(cached.param_evidence.contains_key(&param));
        for (expr, node) in &m.exprs {
            if matches!(
                node,
                crate::def::Expr::Literal {
                    literal: crate::def::Literal::Int(12 | 3)
                }
            ) {
                assert!(cached.type_of_expr.contains_key(&expr));
            }
        }
        assert!(!tcx.has_checked_file(file));
    });
}

#[test]
fn removing_one_file_evicts_its_expressions_without_cooling_other_files() {
    let mut db = TestDatabaseBuilder::default().build();
    let info = FileInfo {
        api_context: APIContext::Bzl,
        is_external: false,
    };
    let a = db.create_file(FileId(0), info.clone(), "1\n".into());
    let b = db.create_file(FileId(1), info, "'other'\n".into());
    // Both modules use the same local expression index.
    let expr = |file| {
        let module = crate::module(&db, file);
        let crate::def::Stmt::Expr { expr } = module[module.top_level[0]] else {
            unreachable!()
        };
        expr
    };
    let (a_id, b_id) = (expr(a), expr(b));
    assert_eq!(a_id.index(), b_id.index());
    db.gcx.with_tcx(&db, |tcx| {
        for file in [a, b] {
            assert!(tcx.diagnostics_for_file(file).is_empty());
        }
        tcx.cx.memo.files.remove(&a).unwrap();
    });
    db.gcx.with_tcx(&db, |tcx| {
        assert_eq!(tcx.infer_expr(b, b_id).widen(), super::Ty::string());
        assert_eq!(tcx.infer_expr(a, a_id).widen(), super::Ty::int());
        assert_eq!((tcx.cx.stats.expr_hits, tcx.cx.stats.expr_misses), (1, 1));
    });
}

#[test]
fn nested_cancellations_do_not_reopen_the_revision_early() {
    let db = TestDatabaseBuilder::default().build();
    let first = db.gcx.cancel();
    let second = db.gcx.cancel();
    drop(first);
    let result = Cancelled::catch(AssertUnwindSafe(|| db.gcx.with_tcx(&db, |_| ())));
    drop(second);
    assert!(matches!(result, Err(Cancelled::Typecheck(_))));
    db.gcx.with_tcx(&db, |_| ());
}

#[test]
fn cancellation_after_evaluation_discards_results_and_restores_reentry() {
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        "answer = missing\n".into(),
    );
    // Keep cancellation active until the query unlocks. A second revision
    // lets us check the thread-local formatting guard without risking a deadlock.
    let other = AssertUnwindSafe(db.gcx.next_revision());
    let current = AssertUnwindSafe(&db.gcx);
    let guard = AssertUnwindSafe(std::cell::OnceCell::new());
    let result = Cancelled::catch(AssertUnwindSafe(|| {
        db.gcx.with_tcx(&db, |tcx| {
            assert!(other.try_with_tcx(tcx.db, |_| ()).is_none());
            assert_eq!(tcx.diagnostics_for_file(file).len(), 1);
            assert!(guard.set(current.cancel()).is_ok());
        });
    }));
    assert!(matches!(result, Err(Cancelled::Typecheck(_))));
    drop(guard);
    assert!(db.gcx.inference_stats().starts_with("queries=0 "));
    let diagnostics = db.gcx.try_with_tcx(&db, |tcx| {
        let diagnostics = tcx.diagnostics_for_file(file);
        assert_eq!(tcx.cx.stats.file_misses, 1);
        diagnostics
    });
    assert_eq!(diagnostics.unwrap().len(), 1);
}

#[test]
fn partial_queries_accumulate_diagnostics_before_a_single_full_check() {
    let mut builder = TestDatabaseBuilder::default();
    builder.set_inference_options(super::InferenceOptions {
        preview_diagnostics: true,
        ..Default::default()
    });
    let mut db = builder.build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        "a = missing_one\nb = missing_two\nc = 3\n".into(),
    );
    for (id, expr) in &crate::module(&db, file).exprs {
        if let crate::def::Expr::Name { name } = expr
            && name.as_str().starts_with("missing_")
        {
            db.gcx.with_tcx(&db, |tcx| tcx.infer_expr(file, id));
        }
    }
    let first = db.gcx.with_tcx(&db, |tcx| {
        assert_eq!(tcx.cx.memo.files[&file].diagnostics.len(), 2);
        assert!(tcx.cx.memo.files[&file].exports.is_none());
        let diagnostics = tcx.diagnostics_for_file(file);
        assert_eq!(tcx.cx.stats.file_misses, 1);
        diagnostics
    });
    assert_eq!(first.len(), 2);
    db.gcx.with_tcx(&db, |tcx| {
        assert_eq!(tcx.diagnostics_for_file(file), first);
        assert_eq!(tcx.cx.stats.file_hits, 1);
    });
    let next = db.gcx.next_revision();
    next.with_tcx(&db, |tcx| {
        assert!(tcx.shared_state.options.preview_diagnostics);
        assert!(tcx.cx.memo.files.is_empty());
        assert_eq!(tcx.diagnostics_for_file(file), first);
        assert_eq!(tcx.cx.stats.file_misses, 1);
    });
    assert_eq!(next.inference_stats(), db.gcx.inference_stats());
}

#[test]
fn interrupted_inference_cannot_publish_half_a_query() {
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        "a = missing\n".into(),
    );
    let cancelled = Cancelled::catch(AssertUnwindSafe(|| {
        db.gcx.with_tcx(&db, |tcx| {
            assert_eq!(tcx.diagnostics_for_file(file).len(), 1);
            // Simulate cancellation after the first part of a compound query.
            TypecheckCancelled.throw();
        });
    }));
    assert!(matches!(cancelled, Err(Cancelled::Typecheck(_))));
    db.gcx.with_tcx(&db, |tcx| {
        assert!(
            tcx.cx.memo.files.is_empty(),
            "cancelled results escaped the transaction"
        );
        assert_eq!(tcx.diagnostics_for_file(file).len(), 1);
    });
}

#[test]
fn specialization_budget_is_bounded_even_across_many_distinct_calls() {
    use std::fmt::Write as _;
    let mut db = TestDatabaseBuilder::default().build();
    let mut code = String::from("def identity(arg):\n    return arg\n\n");
    for i in 1..=48 {
        writeln!(&mut code, "v{i} = identity(({}))", "1,".repeat(i)).unwrap();
    }
    let file = db.create_file(
        FileId(0),
        FileInfo {
            api_context: APIContext::Bzl,
            is_external: false,
        },
        code,
    );
    db.gcx.with_tcx(&db, |tcx| {
        let diagnostics = tcx.diagnostics_for_file(file);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let count = tcx.cx.memo.specialized_func_ret_ty.len();
        assert!((1..=16).contains(&count), "specializations {count}");
    });
}

fn single_shape_fixture() -> (
    crate::test_database::TestDatabase,
    pesto_common::File,
    crate::def::ExprId,
    crate::def::ExprId,
) {
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo { api_context: APIContext::Bzl, is_external: false },
        format!("def identity(arg):\n    # {}\n    return arg\n\na = identity((1,))\nb = identity((1, 2))\n", "x".repeat(66 * 1024)),
    );
    let module = crate::module(&db, file);
    let call = |index: usize| {
        let crate::def::Stmt::Assign { rhs, .. } = module[module.top_level[index]] else {
            panic!("expected assignment")
        };
        rhs
    };
    let first = call(1);
    let second = call(2);
    (db, file, first, second)
}

#[test]
fn cached_fallback_remains_valid_when_the_other_writer_unwinds() {
    let (db, file, first, second) = single_shape_fixture();
    db.gcx.with_tcx(&db, |tcx| {
        tcx.infer_expr(file, first);
        assert_eq!(tcx.cx.memo.specialized_func_ret_ty.len(), 1);
    });
    let fallback = db.gcx.interactive().with_tcx(&db, |tcx| {
        let ty = tcx.infer_expr(file, second);
        assert_eq!(tcx.cx.stats.budget_fallbacks, 1);
        ty
    });
    // Drop just the first memo. The interactive memo still relies on the
    // original budget decision for the second call.
    let aborted = Cancelled::catch(AssertUnwindSafe(|| {
        db.gcx.with_tcx(&db, |_| TypecheckCancelled.throw());
    }));
    assert!(matches!(aborted, Err(Cancelled::Typecheck(_))));
    db.gcx.with_tcx(&db, |tcx| {
        let after = tcx.infer_expr(file, second);
        assert_eq!(tcx.cx.stats.budget_fallbacks, 1);
        assert_eq!(after, fallback);
    });
}

#[test]
fn aborted_specialization_does_not_spend_the_other_writers_budget() {
    let (db, file, first, second) = single_shape_fixture();
    let cancelled = Cancelled::catch(AssertUnwindSafe(|| {
        db.gcx.with_tcx(&db, |tcx| {
            tcx.infer_expr(file, first);
            assert_eq!(tcx.cx.memo.specialized_func_ret_ty.len(), 1);
            TypecheckCancelled.throw();
        });
    }));
    assert!(matches!(cancelled, Err(Cancelled::Typecheck(_))));
    db.gcx.interactive().with_tcx(&db, |tcx| {
        tcx.infer_expr(file, second);
        assert_eq!(tcx.cx.memo.specialized_func_ret_ty.len(), 1);
        assert_eq!(tcx.cx.stats.budget_fallbacks, 0);
    });
}

#[test]
fn specialization_work_limit_scales_with_body_size_and_reuses_identical_shapes() {
    // At 66 KiB the first shape fits, a second distinct shape exceeds 128 KiB.
    let mut db = TestDatabaseBuilder::default().build();
    let file = db.create_file(
        FileId(0),
        FileInfo { api_context: APIContext::Bzl, is_external: false },
        format!("def identity(arg):\n    # {}\n    return arg\n\na = identity((1,))\nb = identity((2,))\nc = identity((1, 2))\n", "x".repeat(66 * 1024)),
    );
    db.gcx.with_tcx(&db, |tcx| {
        let diagnostics = tcx.diagnostics_for_file(file);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(tcx.cx.memo.specialized_func_ret_ty.len(), 1);
        assert_eq!(tcx.cx.stats.budget_fallbacks, 1);
    });
}

#[test]
fn validation_skips_an_opaque_module_with_only_a_forwarding_reader() {
    let mut db = TestDatabaseBuilder::default().build();
    let info = FileInfo {
        api_context: APIContext::Bzl,
        is_external: false,
    };
    let source = db.create_file(FileId(0), info.clone(), "value = 1 + 2\n".into());
    db.register_load("//:source.bzl", FileId(0));
    let reader = db.create_file(
        FileId(1),
        info,
        "load('//:source.bzl', original = 'value')\nvalue = original\n".into(),
    );
    db.gcx.with_tcx(&db, |tcx| {
        tcx.diagnostics_for_file(source);
        tcx.diagnostics_for_file(reader);
    });
    let old = std::sync::Arc::clone(&db.gcx);
    let guard = old.cancel();
    db.update_file(FileId(0), "value = 'a' + 'b'\n".into());
    db.gcx = guard.next_revision_after_edits(&[source], None).into();
    drop(guard);
    db.gcx.interactive().with_tcx(&db, |tcx| {
        assert!(!tcx.has_checked_file(reader));
    });
    db.gcx.with_tcx(&db, |tcx| {
        // No migration is possible. Leave the producer absent until requested.
        assert!(!tcx.cx.memo.files.contains_key(&source));
        assert!(!tcx.has_checked_file(reader));
        tcx.diagnostics_for_file(reader);
        let exports = tcx.cx.memo.files[&reader].exports.as_ref().unwrap();
        assert_eq!(
            exports[&crate::Name::from_str("value")].widen(),
            super::Ty::string()
        );
    });
}
