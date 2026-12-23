//! Infer dictionary keys and value types from forwarded, local and caller evidence.

use std::sync::Arc;

use pesto_common::File;
use pesto_common::InFile;
use rustc_hash::FxHashSet;
pub(super) use syntax::KwargsBody;

use super::parameters::concrete_candidates;
use super::parameters::is_concrete_ty;
use super::parameters::merge_inferred_param_ty;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::InternedString;
use crate::def::Param;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::typeck::DictLiteral;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::resolve_type_ref;

mod body;
mod forwarding;
mod syntax;
mod validation;

pub(super) const MAX_FORWARDING_DEPTH: usize = 4;
const MAX_KNOWN_KWARG_KEYS: usize = 256;

#[derive(Default)]
struct KwargsEvidence {
    known_keys: Vec<(InternedString, Ty)>,
    values: Vec<Ty>,
    constraints: Vec<Ty>,
    heterogeneous: bool,
}

impl TyContext<'_> {
    pub(super) fn infer_kwargs_dict_param(
        &mut self,
        file: File,
        module: &crate::def::Module,
        stmt_id: StmtId,
        kw_name: &Name,
    ) -> Ty {
        let Stmt::Def { func, stmts } = &module[stmt_id] else {
            return Ty::dict(self.string_ty(), self.unknown_ty(), None);
        };
        let own_param_names: FxHashSet<Name> = func
            .params(self.db)
            .iter()
            .filter_map(|pid| match &module[*pid] {
                Param::Simple { name, .. } if !name.is_missing() => Some(name.clone()),
                _ => None,
            })
            .collect();
        let ret_type_ref = func.ret_type_ref(self.db);
        let explicit_ret_val_ty = ret_type_ref.as_ref().and_then(|tr| {
            let (ret_ty, _) = resolve_type_ref(
                self,
                tr,
                Some(InFile {
                    file,
                    value: stmt_id,
                }),
            );
            match ret_ty.kind() {
                TyKind::Dict(_, v, _) if is_concrete_ty(v) => Some(v.widen()),
                _ => None,
            }
        });

        let body = KwargsBody::new(module, stmts, kw_name);
        let body_keys = body.keys(self.db);
        let mut evidence = KwargsEvidence::default();

        // (a) Forwarded callees.
        let mut visited_stmts = FxHashSet::default();
        visited_stmts.insert(InFile {
            file,
            value: stmt_id,
        });
        for call in body.forwarding_calls() {
            if self.expr_references_active_param(file, module, call.callee) {
                continue;
            }
            let callee_ty = self.infer_expr(file, call.callee);
            self.collect_forwarded_kwargs_info(
                &callee_ty,
                &own_param_names,
                &call.explicit_kws,
                &body_keys.accessed_keys,
                0,
                &mut visited_stmts,
                &mut evidence,
            );
        }

        // (b) Direct body usages of kwargs.
        self.collect_kwargs_body_usage(
            file,
            module,
            stmts,
            &body.aliases,
            explicit_ret_val_ty.as_ref(),
            &mut evidence,
        );

        let concrete_body_vals = concrete_candidates(evidence.values);
        let concrete_constrained_vals = concrete_candidates(evidence.constraints);
        let mut known_keys = evidence.known_keys;

        // (c) Call-site fallback when not heterogeneous forwarding and body yielded no value type.
        let val_candidates = if !concrete_constrained_vals.is_empty() {
            concrete_constrained_vals
        } else if evidence.heterogeneous {
            Vec::new()
        } else if !concrete_body_vals.is_empty() {
            concrete_body_vals
        } else {
            let mut caller_val_tys = Vec::new();
            self.collect_caller_kwargs_tys(
                file,
                module,
                stmt_id,
                &own_param_names,
                &mut known_keys,
                &mut caller_val_tys,
            );
            caller_val_tys
        };

        let final_val_ty = if val_candidates.is_empty() {
            self.unknown_ty()
        } else {
            let merged = merge_inferred_param_ty(self.db, None, None, false, val_candidates);
            match merged.kind() {
                TyKind::Union(tys) if tys.len() > 3 => self.unknown_ty(),
                _ => merged,
            }
        };

        let dict_lit = (!known_keys.is_empty()).then(|| {
            Arc::new(DictLiteral {
                expr: None,
                known_keys: known_keys.into_boxed_slice(),
            })
        });
        Ty::dict(self.string_ty(), final_val_ty, dict_lit)
    }

    fn collect_caller_kwargs_tys(
        &mut self,
        file: File,
        module: &crate::def::Module,
        def_stmt_id: StmtId,
        own_param_names: &FxHashSet<Name>,
        known_keys: &mut Vec<(InternedString, Ty)>,
        out_val_tys: &mut Vec<Ty>,
    ) {
        let mut kw_args = Vec::new();
        let mut unpacked_args = Vec::new();
        self.for_each_caller(file, module, def_stmt_id, |args| {
            for arg in args {
                match arg {
                    Argument::Keyword { name, expr }
                        if !name.is_missing() && !own_param_names.contains(name) =>
                    {
                        kw_args.push((name.clone(), *expr));
                    }
                    Argument::UnpackedDict { expr } => unpacked_args.push(*expr),
                    _ => {}
                }
            }
        });
        for (name, expr) in kw_args {
            if self.expr_references_active_param(file, module, expr) {
                continue;
            }
            let ty = self.infer_expr(file, expr).widen();
            insert_known_key(self.db, known_keys, name.as_str(), ty.clone());
            if is_concrete_ty(&ty) && !matches!(ty.kind(), TyKind::None | TyKind::Never) {
                out_val_tys.push(ty);
            }
        }
        for expr in unpacked_args {
            if self.expr_references_active_param(file, module, expr) {
                continue;
            }
            let ty = self.infer_expr(file, expr);
            let TyKind::Dict(_, dv, lit) = ty.kind() else {
                continue;
            };
            if let Some(lit) = lit {
                // Only a complete literal lets us remove bound parameters from
                // the value type. A dynamic key can still contribute a value.
                let bound = |key: &InternedString| {
                    !own_param_names.is_empty()
                        && own_param_names.contains(&Name::from_str(key.value(self.db)))
                };
                let filtered_literal = matches!(&module[expr], Expr::Dict { entries }
                    if entries.len() == lit.known_keys.len())
                    && lit.known_keys.iter().any(|(key, _)| bound(key));
                for (key, value) in &lit.known_keys {
                    if bound(key) {
                        continue;
                    }
                    insert_known_key(self.db, known_keys, key.value(self.db), value.clone());
                    if filtered_literal {
                        out_val_tys.push(value.clone());
                    }
                }
                if filtered_literal {
                    continue;
                }
            }
            if is_concrete_ty(dv) && !matches!(dv.kind(), TyKind::None | TyKind::Never) {
                out_val_tys.push(dv.widen());
            }
        }
    }
}

fn insert_known_key(
    db: &dyn crate::Db,
    known_keys: &mut Vec<(InternedString, Ty)>,
    key_str: &str,
    new_ty: Ty,
) {
    let key = InternedString::new(db, key_str.to_string().into_boxed_str());
    let new_ty = new_ty.widen();
    if let Some((_, existing)) = known_keys.iter_mut().find(|(k, _)| *k == key) {
        if new_ty.is_unknown() || new_ty.is_any() || matches!(new_ty.kind(), TyKind::Never) {
            return;
        }
        if existing.is_unknown() || existing.is_any() || matches!(existing.kind(), TyKind::Never) {
            *existing = new_ty;
            return;
        }
        // Avoid downgrading e.g. `list[Label]` to `list[Unknown]`.
        if assign_tys(db, &new_ty, existing) {
            return;
        }
        if assign_tys(db, existing, &new_ty) {
            *existing = new_ty;
            return;
        }
        *existing = Ty::union([existing.clone(), new_ty].into_iter());
    } else if known_keys.len() < MAX_KNOWN_KWARG_KEYS {
        known_keys.push((key, new_ty));
    }
}

#[cfg(test)]
mod tests {
    use pesto_common::Db as _;

    use super::KwargsBody;
    use super::insert_known_key;
    use crate::Fixture;
    use crate::Name;
    use crate::def::Expr;
    use crate::def::Stmt;
    use crate::module;
    use crate::test_database::TestDatabaseBuilder;
    use crate::typeck::Ty;
    use crate::typeck::TyKind;

    fn check_unpacked_kwargs(source: &str, expected_keys: &[&str], expected_value: Ty) {
        let mut db = TestDatabaseBuilder::default().build();
        let (_, file) = Fixture::from_single_file(&mut db, source);
        let file = db.get_file(file).unwrap();
        db.gcx.with_tcx(&db, |tcx| {
            let module = module(tcx.db, file);
            let Stmt::Def { func, .. } = &module[module.top_level[0]] else {
                unreachable!()
            };
            let kwargs = tcx.infer_param(file, *func.params(tcx.db).last().unwrap());
            let TyKind::Dict(_, value, literal) = kwargs.kind() else {
                panic!("expected kwargs dict, got {kwargs:?}")
            };
            let keys: Vec<_> = literal
                .iter()
                .flat_map(|lit| &lit.known_keys)
                .map(|(key, _)| key.value(tcx.db).as_ref())
                .collect();
            assert_eq!(keys, expected_keys);
            assert_eq!(*value, expected_value);
        });
    }

    #[test]
    fn unpacked_kwargs_exclude_regular_and_keyword_only_parameters() {
        check_unpacked_kwargs(
            r#"
def wrapper(name, *args, mode, **kwargs):
    pass
wrapper(**{"name": "x", "mode": 1, "enabled": True, "args": False, "kwargs": True})
"#,
            &["enabled", "args", "kwargs"],
            Ty::bool(),
        );
    }

    #[test]
    fn unpacked_kwargs_with_only_named_parameters_supply_no_value_type() {
        check_unpacked_kwargs(
            "def wrapper(name, **kwargs):\n    pass\nwrapper(**{'name': 'x'})\n",
            &[],
            Ty::unknown(),
        );
    }

    #[test]
    fn unpacked_kwargs_preserve_dynamic_values_when_known_keys_are_consumed() {
        check_unpacked_kwargs(
            r#"
def wrapper(name, **kwargs):
    pass
def call(key):
    wrapper(**{"name": 1, key: 2})
"#,
            &[],
            Ty::int(),
        );
    }

    #[test]
    fn copied_kwargs_follow_branches_but_stop_at_nested_functions() {
        let mut db = TestDatabaseBuilder::default().build();
        let (_, file) = Fixture::from_single_file(
            &mut db,
            r#"
def wrapper(**kwargs):
    copy = dict(kwargs)
    if "flag" in copy:
        copy["written"] = 1
        first(explicit = 1, **copy)
    else:
        second(**kwargs)
    unused = lambda: skipped(**copy)
    def inner():
        copy.pop("hidden")
        skipped(**kwargs)
"#,
        );
        let module = module(&db, db.get_file(file).unwrap());
        let Stmt::Def { stmts, .. } = &module[module.top_level[0]] else {
            unreachable!()
        };
        let name = Name::from_str("kwargs");
        let body = KwargsBody::new(module, stmts, &name);
        let keys = body.keys(&db);
        assert_eq!(
            keys.accessed_keys,
            ["flag", "written"]
                .map(Name::from_str)
                .into_iter()
                .collect()
        );
        let calls = body.forwarding_calls();
        let callees: Vec<_> = calls
            .iter()
            .map(|call| {
                let Expr::Name { name } = &module[call.callee] else {
                    unreachable!()
                };
                name.as_str()
            })
            .collect();
        assert_eq!(callees, ["first", "second"]);
        assert_eq!(
            calls[0].explicit_kws.as_slice(),
            [Name::from_str("explicit")]
        );
    }

    #[test]
    fn key_budget_still_allows_refining_existing_keys() {
        let db = TestDatabaseBuilder::default().build();
        let mut keys = Vec::new();
        for i in 0..257 {
            insert_known_key(&db, &mut keys, &i.to_string(), Ty::unknown());
        }
        insert_known_key(&db, &mut keys, "0", Ty::int());
        insert_known_key(&db, &mut keys, "0", Ty::unknown());
        assert_eq!(keys.len(), 256);
        assert_eq!(keys[0].1, Ty::int());
        assert_eq!(keys[255].0.value(&db).as_ref(), "255");
    }
}
