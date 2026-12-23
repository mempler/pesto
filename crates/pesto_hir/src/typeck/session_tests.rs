use std::panic::AssertUnwindSafe;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::FileInfo;

use super::Cancelled;
use super::TypecheckCancelled;
use crate::test_database::TestDatabaseBuilder;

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
            tcx.cx.memo.type_of_expr.is_empty(),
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
