//! Function returns and call-site specialization. Recursive definitions fall back to
//! Unknown until their outer evaluation finishes.

use std::sync::Arc;

use either::Either;
use pesto_common::File;
use smallvec::SmallVec;
use smallvec::smallvec;

use super::parameters::ty_contains_unknown_any_or_union;
use super::parameters::ty_contains_unknown_or_any;
use crate::def::Expr;
use crate::def::Literal;
use crate::def::Param;
use crate::def::ParamId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::scope::FunctionDef;
use crate::module;
use crate::source_map;
use crate::typeck::FileParamId;
use crate::typeck::InferenceMemo;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::call::Slot;
use crate::typeck::call::SlotProvider;
use crate::typeck::call::Slots;
use crate::typeck::resolve_type_ref;

// Bound both retained shapes and the approximate amount of body work
// per definition in a revision. Reusing an existing shape is free.
const MAX_SPECIALIZATIONS: usize = 16;
const MAX_SPECIALIZED_BYTES: usize = 128 * 1024;

impl TyContext<'_> {
    pub(super) fn infer_func_call_ret_ty(
        &mut self,
        def: &FunctionDef,
        slots: &Slots,
        arg_tys: &[Ty],
    ) -> Ty {
        let base_ret_ty = self.infer_func_ret_ty(def);
        let FunctionDef::Def { stmt, func } = def else {
            return base_ret_ty;
        };
        if func.ret_type_ref(self.db).is_some()
            || self.cx.specialization_depth >= 3
            || self.cx.active_func_ret_ty.contains(stmt)
        {
            return base_ret_ty;
        }

        let def_file = func.file(self.db);
        let def_module = module(self.db, def_file);
        let mut bound_params: SmallVec<[(usize, ParamId, Ty); 4]> = smallvec![];
        for (idx, (param_id, slot)) in func
            .params(self.db)
            .iter()
            .copied()
            .zip(slots.slots.iter())
            .enumerate()
        {
            if !matches!(&def_module[param_id], Param::Simple { type_ref: None, .. }) {
                continue;
            }
            let arg_idx = match slot {
                Slot::Positional {
                    provider: SlotProvider::Single(_, i),
                }
                | Slot::Keyword {
                    provider: SlotProvider::Single(_, i),
                    ..
                } => *i,
                _ => continue,
            };
            let arg_ty = arg_tys[arg_idx].widen();
            if arg_ty.is_unknown()
                || arg_ty.is_any()
                || arg_ty.is_unbound()
                || matches!(arg_ty.kind(), TyKind::Never)
            {
                continue;
            }
            bound_params.push((idx, param_id, arg_ty));
        }

        if bound_params.is_empty() {
            return base_ret_ty;
        }

        let should_specialize = ty_contains_unknown_or_any(&base_ret_ty)
            || bound_params.iter().any(|(_, param_id, arg_ty)| {
                let param_ty = self.infer_param(def_file, *param_id);
                ty_contains_unknown_any_or_union(&param_ty) && !Ty::eq(&param_ty, arg_ty)
            });
        if !should_specialize {
            return base_ret_ty;
        }

        let cache_key = (
            *stmt,
            bound_params
                .iter()
                .map(|(idx, _, ty)| (*idx, ty.clone()))
                .collect::<SmallVec<[(usize, Ty); 4]>>(),
        );
        if let Some(cached) = self.cx.memo.specialized_func_ret_ty.get(&cache_key) {
            return cached.clone();
        }

        let body_bytes = source_map(self.db, def_file)
            .stmt_map_back
            .get(&stmt.value)
            .map_or(0, |ptr| {
                usize::from(ptr.syntax_node_ptr().text_range().len())
            });
        let count = self.cx.memo.specialization_counts.entry(*stmt).or_default();
        if *count >= MAX_SPECIALIZATIONS
            || body_bytes.saturating_mul(*count + 1) > MAX_SPECIALIZED_BYTES
        {
            self.cx.stats.budget_fallbacks += 1;
            return base_ret_ty;
        }
        *count += 1;

        // A specialization has private expression, flow, evidence and diagnostic
        // tables. Transfer the budget and completed specializations so nested
        // calls share one limit without copying every cached call shape.
        let memo = &mut self.cx.memo;
        let mut child_cx = crate::typeck::InferenceContext {
            memo: InferenceMemo {
                resolved_load_stmts: memo.resolved_load_stmts.clone(),
                type_of_load_item: memo.type_of_load_item.clone(),
                specialized_func_ret_ty: std::mem::take(&mut memo.specialized_func_ret_ty),
                specialization_counts: std::mem::take(&mut memo.specialization_counts),
                ..Default::default()
            },
            stats: std::mem::take(&mut self.cx.stats),
            load_resolution_stack: self.cx.load_resolution_stack.clone(),
            active_func_ret_ty: self.cx.active_func_ret_ty.clone(),
            specialization_depth: self.cx.specialization_depth + 1,
            ..Default::default()
        };
        for (_, param_id, arg_ty) in &bound_params {
            let key = FileParamId::new(def_file, *param_id);
            child_cx.memo.type_of_param.insert(key, arg_ty.clone());
            child_cx.specialized_params.push(key);
        }

        let mut child_tcx = TyContext {
            db: self.db,
            cx: &mut child_cx,
            intrinsics: self.intrinsics,
            shared_state: Arc::clone(&self.shared_state),
        };
        let specialized = child_tcx.infer_func_ret_ty(def);
        memo.specialized_func_ret_ty = child_cx.memo.specialized_func_ret_ty;
        memo.specialization_counts = child_cx.memo.specialization_counts;
        self.cx.stats = child_cx.stats;

        let result = if specialized.is_unknown()
            || (matches!(specialized.kind(), TyKind::Never)
                && !matches!(base_ret_ty.kind(), TyKind::Never))
        {
            base_ret_ty
        } else {
            specialized
        };
        self.cx
            .memo
            .specialized_func_ret_ty
            .insert(cache_key, result.clone());
        result
    }

    pub(crate) fn infer_func_ret_ty(&mut self, def: &FunctionDef) -> Ty {
        if let Some(type_ref) = def.func().ret_type_ref(self.db) {
            return resolve_type_ref(self, &type_ref, def.stmt()).0;
        }

        match def {
            FunctionDef::Lambda { body, .. } => {
                if !self.cx.active_lambda_ret_ty.insert(*body) {
                    return self.unknown_ty();
                }
                let raw = self.infer_expr(body.file, body.value);
                self.cx.active_lambda_ret_ty.remove(body);
                if raw.is_unbound() {
                    self.unknown_ty()
                } else {
                    raw.widen()
                }
            }
            FunctionDef::Def { stmt, .. } => {
                if let Some(ty) = self.cx.memo.func_ret_ty.get(stmt) {
                    return ty.clone();
                }
                if !self.cx.active_func_ret_ty.insert(*stmt) {
                    return self.unknown_ty();
                }

                let file = stmt.file;
                let module = module(self.db, file);
                let mut return_tys = Vec::new();
                let mut has_bare_return = false;
                let definitely_terminates = if let Stmt::Def { stmts, .. } = &module[stmt.value] {
                    self.collect_return_tys(
                        file,
                        module,
                        stmts,
                        &mut return_tys,
                        &mut has_bare_return,
                    );
                    self.stmts_definitely_terminate(file, module, stmts)
                } else {
                    false
                };

                let ty = if return_tys.is_empty() {
                    if !has_bare_return && definitely_terminates {
                        Ty::never()
                    } else {
                        self.none_ty()
                    }
                } else {
                    if has_bare_return || !definitely_terminates {
                        return_tys.push(self.none_ty());
                    }
                    Ty::union(return_tys.into_iter())
                };

                self.cx.active_func_ret_ty.remove(stmt);
                if self.cx.active_params.is_empty() && self.cx.active_func_ret_ty.is_empty() {
                    self.cx.memo.func_ret_ty.insert(*stmt, ty.clone());
                }
                ty
            }
        }
    }

    fn collect_return_tys(
        &mut self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
        return_tys: &mut Vec<Ty>,
        has_bare_return: &mut bool,
    ) {
        for stmt_id in stmts {
            match &module[*stmt_id] {
                Stmt::Return { expr: Some(expr) } => {
                    let raw = self.infer_expr(file, *expr);
                    let ty = if raw.is_unbound() {
                        self.unknown_ty()
                    } else {
                        raw.widen()
                    };
                    return_tys.push(ty);
                }
                Stmt::Return { expr: None } => {
                    *has_bare_return = true;
                }
                Stmt::If {
                    if_stmts,
                    elif_or_else_stmts,
                    ..
                } => {
                    self.collect_return_tys(file, module, if_stmts, return_tys, has_bare_return);
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_return_tys(
                                file,
                                module,
                                &[*elif_stmt],
                                return_tys,
                                has_bare_return,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_return_tys(
                                file,
                                module,
                                else_stmts,
                                return_tys,
                                has_bare_return,
                            );
                        }
                        None => {}
                    }
                }
                Stmt::For { stmts, .. } => {
                    self.collect_return_tys(file, module, stmts, return_tys, has_bare_return);
                }
                // Do not descend into nested `def` bodies.
                _ => {}
            }
        }
    }

    pub(super) fn stmts_definitely_terminate(
        &mut self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
    ) -> bool {
        for stmt_id in stmts {
            match &module[*stmt_id] {
                Stmt::Return { .. } => return true,
                Stmt::Expr { expr } | Stmt::Assign { rhs: expr, .. } => {
                    let expr = Self::unwrap_paren_expr(module, *expr);
                    if !matches!(module[expr], Expr::Call { .. }) {
                        continue;
                    }
                    // Avoid pulling in an imported macro or inferring the RHS of
                    // every assignment just to determine whether control can exit.
                    let external = file.is_external(self.db);
                    if !external
                        && matches!(module[*stmt_id], Stmt::Expr { .. })
                        && matches!(self.infer_expr(file, expr).kind(), TyKind::Never)
                    {
                        return true;
                    }
                    // An annotated wrapper may be declared to return None but
                    // always fail. Use the same bounded proof as flow analysis.
                    if (external || self.shared_state.options.preview_diagnostics)
                        && self.call_expr_returns_never(file, expr)
                    {
                        return true;
                    }
                }
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    // Only require termination on branches the test can reach.
                    let condition = match module[Self::unwrap_paren_expr(module, *test)] {
                        Expr::Literal {
                            literal: Literal::Bool(value),
                        } => Some(value),
                        _ => None,
                    };
                    let else_stmts: &[StmtId] = match elif_or_else_stmts {
                        Some(Either::Left(elif)) => std::slice::from_ref(elif),
                        Some(Either::Right(stmts)) => stmts,
                        None => &[],
                    };
                    if (condition == Some(true)
                        || self.stmts_definitely_terminate(file, module, else_stmts))
                        && (condition == Some(false)
                            || self.stmts_definitely_terminate(file, module, if_stmts))
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
}
