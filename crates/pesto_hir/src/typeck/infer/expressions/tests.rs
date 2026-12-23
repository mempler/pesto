use pesto_common::Db as _;

use crate::Fixture;
use crate::def::Expr;
use crate::def::Stmt;
use crate::module;
use crate::test_database::TestDatabaseBuilder;
use crate::typeck::Ty;

#[test]
fn nested_calls_and_accesses_keep_per_key_and_tuple_types_on_a_warm_query() {
    let mut builder = TestDatabaseBuilder::default();
    builder.add_function("struct");
    let mut db = builder.build();
    let (_, file) = Fixture::from_single_file(
        &mut db,
        r#"
struct(config={"enabled": True, "size": 1}).config["enabled"]
("item", 1)[0].upper()[:2]
("item", 1)[2]
"#,
    );
    let file = db.get_file(file).unwrap();
    let module = module(&db, file);
    for warm in [false, true] {
        db.gcx.with_tcx(&db, |tcx| {
            for (&stmt, expected) in
                module
                    .top_level
                    .iter()
                    .zip([Ty::bool(), Ty::string(), Ty::unknown()])
            {
                let Stmt::Expr { expr } = module[stmt] else {
                    unreachable!()
                };
                assert_eq!(tcx.infer_expr(file, expr).widen(), expected);
            }
            if warm {
                assert_eq!(tcx.cx.stats.expr_misses, 0);
                assert_eq!(tcx.cx.stats.expr_hits, 3);
            }
        });
    }
    let diagnostics = db.gcx.with_tcx(&db, |tcx| tcx.diagnostics_for_file(file));
    assert_eq!(diagnostics.len(), 1);
    assert!(
        diagnostics[0]
            .message
            .starts_with("Index 2 is out of range")
    );
}

#[test]
fn incomplete_field_infers_the_receiver_but_leaves_the_access_uncached() {
    let mut db = TestDatabaseBuilder::default().build();
    let (_, file) = Fixture::from_single_file(&mut db, "missing.\n");
    let file = db.get_file(file).unwrap();
    let module = module(&db, file);
    let Stmt::Expr { expr } = module[module.top_level[0]] else {
        unreachable!()
    };
    let Expr::Dot { expr: receiver, .. } = module[expr] else {
        unreachable!()
    };
    db.gcx.with_tcx(&db, |tcx| {
        assert!(tcx.infer_expr(file, expr).is_unknown());
        let cached = &tcx.cx.memo.file(file).type_of_expr;
        assert!(cached.contains_key(&receiver));
        assert!(!cached.contains_key(&expr));
        let diagnostics = tcx.diagnostics_for_file(file);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "\"missing\" is not defined");
    });
}

#[test]
fn call_reports_callee_then_argument_errors_in_source_order() {
    let mut db = TestDatabaseBuilder::default().build();
    let (_, file) = Fixture::from_single_file(&mut db, "missing(x=1, **{}, 2, *[3])\n");
    let file = db.get_file(file).unwrap();
    let module = module(&db, file);
    let Stmt::Expr { expr } = module[module.top_level[0]] else {
        unreachable!()
    };
    db.gcx.with_tcx(&db, |tcx| {
        assert!(tcx.infer_expr(file, expr).is_unknown());
        let diagnostics = tcx.diagnostics_for_file(file);
        assert_eq!(
            diagnostics
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>(),
            [
                "\"missing\" is not defined",
                "Positional argument cannot follow keyword arguments",
                "Positional argument cannot follow keyword argument unpacking",
                "Unpacked iterable argument cannot follow keyword arguments",
                "Unpacked iterable argument cannot follow keyword argument unpacking",
            ]
        );
    });
}
