//! Container literals, mutations and dictionary operations. Avoid revisiting the same
//! mutation while refining a container.

use std::sync::Arc;

use either::Either;
use pesto_common::File;
use pesto_syntax::ast::ArithAssignOp;
use pesto_syntax::ast::AssignOp;

use super::expressions::keyword_arg_name_ptr;
use super::expressions::with_attr_source;
use super::parameters::is_name_expr;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::InternedString;
use crate::def::Literal;
use crate::def::Param;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::scope::ExecutionScopeId;
use crate::def::scope::FunctionDef;
use crate::module;
use crate::typeck::DictLiteral;
use crate::typeck::FileExprId;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::builtins::collect_iterable_elem_tys;

impl TyContext<'_> {
    pub(super) fn refine_empty_container_from_mutations(
        &mut self,
        file: File,
        expr: ExprId,
        name: &Name,
        source_ty: Ty,
        execution_scope: ExecutionScopeId,
    ) -> Ty {
        if !self.cx.flow_node_in_progress.is_empty() {
            return source_ty;
        }
        let key = FileExprId::new(file, expr);
        if !self.cx.active_container_refinements.insert(key) {
            return source_ty;
        }
        // Temporarily cache the empty container type so self-referential mutations
        // (e.g. `xs.append(xs[0])`) read `list[Unknown]` instead of looping.
        self.cx
            .memo
            .file_mut(file)
            .type_of_expr
            .insert(expr, source_ty.clone());

        let mod_info = module(self.db, file);
        let stmts: &[StmtId] = match execution_scope {
            ExecutionScopeId::Module => &mod_info.top_level,
            ExecutionScopeId::Def(def_stmt) => {
                if let Stmt::Def { stmts, .. } = &mod_info[def_stmt] {
                    stmts
                } else {
                    self.cx.active_container_refinements.remove(&key);
                    self.cx.memo.file_mut(file).type_of_expr.remove(&expr);
                    return source_ty;
                }
            }
            ExecutionScopeId::Comp(_) | ExecutionScopeId::Lambda(_) => {
                self.cx.active_container_refinements.remove(&key);
                self.cx.memo.file_mut(file).type_of_expr.remove(&expr);
                return source_ty;
            }
        };

        let is_list = matches!(source_ty.kind(), TyKind::List(_));
        let mut list_elems = Vec::new();
        let mut dict_keys = Vec::new();
        let mut dict_vals = Vec::new();
        self.collect_empty_container_mutations(
            file,
            mod_info,
            stmts,
            name,
            is_list,
            &mut list_elems,
            &mut dict_keys,
            &mut dict_vals,
        );
        self.cx.active_container_refinements.remove(&key);
        self.cx.memo.file_mut(file).type_of_expr.remove(&expr);

        let is_concrete = |ty: &Ty| {
            !matches!(
                ty.kind(),
                TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never
            )
        };
        if is_list {
            let elems: Vec<Ty> = list_elems.into_iter().filter(is_concrete).collect();
            if elems.is_empty() {
                source_ty
            } else {
                Ty::list(Ty::union(elems.into_iter()))
            }
        } else {
            let keys: Vec<Ty> = dict_keys.into_iter().filter(is_concrete).collect();
            let vals: Vec<Ty> = dict_vals.into_iter().filter(is_concrete).collect();
            if keys.is_empty() && vals.is_empty() {
                source_ty
            } else {
                let key_ty = if keys.is_empty() {
                    Ty::unknown()
                } else {
                    Ty::union(keys.into_iter())
                };
                let val_ty = if vals.is_empty() {
                    Ty::unknown()
                } else {
                    Ty::union(vals.into_iter())
                };
                Ty::dict(key_ty, val_ty, None)
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_empty_container_mutations(
        &mut self,
        file: File,
        mod_info: &crate::def::Module,
        stmts: &[StmtId],
        name: &Name,
        is_list: bool,
        list_elems: &mut Vec<Ty>,
        dict_keys: &mut Vec<Ty>,
        dict_vals: &mut Vec<Ty>,
    ) {
        for stmt_id in stmts {
            match &mod_info[*stmt_id] {
                Stmt::Expr { expr } => {
                    let Expr::Call { callee, args } = &mod_info[*expr] else {
                        continue;
                    };
                    let Expr::Dot { expr: recv, field } = &mod_info[*callee] else {
                        continue;
                    };
                    if !is_name_expr(mod_info, *recv, name) {
                        continue;
                    }
                    if is_list {
                        match field.as_str() {
                            "append" => {
                                if let Some(Argument::Simple { expr: arg }) = args.first() {
                                    list_elems.push(self.infer_expr(file, *arg).widen());
                                }
                            }
                            "insert" => {
                                if let Some(Argument::Simple { expr: arg }) = args.get(1) {
                                    list_elems.push(self.infer_expr(file, *arg).widen());
                                }
                            }
                            "extend" => {
                                if let Some(Argument::Simple { expr: arg }) = args.first() {
                                    let arg_ty = self.infer_expr(file, *arg);
                                    collect_iterable_elem_tys(&arg_ty, list_elems);
                                }
                            }
                            _ => {}
                        }
                    } else {
                        match field.as_str() {
                            "setdefault" => {
                                if let Some(Argument::Simple { expr: key_arg }) = args.first() {
                                    dict_keys.push(self.infer_expr(file, *key_arg).widen());
                                }
                                if let Some(Argument::Simple { expr: val_arg }) = args.get(1) {
                                    dict_vals.push(self.infer_expr(file, *val_arg).widen());
                                }
                            }
                            "update" => {
                                if let Some(Argument::Simple { expr: arg }) = args.first() {
                                    let arg_ty = self.infer_expr(file, *arg);
                                    if let TyKind::Dict(dk, dv, _) = arg_ty.kind() {
                                        dict_keys.push(dk.widen());
                                        dict_vals.push(dv.widen());
                                    }
                                }
                                for arg in args {
                                    if let Argument::Keyword { expr: val_arg, .. } = arg {
                                        dict_keys.push(Ty::string());
                                        dict_vals.push(self.infer_expr(file, *val_arg).widen());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Stmt::Assign { lhs, rhs, op, .. } => {
                    if is_list {
                        if matches!(op, Some(AssignOp::Arith(ArithAssignOp::Add)))
                            && is_name_expr(mod_info, *lhs, name)
                        {
                            let rhs_ty = self.infer_expr(file, *rhs);
                            collect_iterable_elem_tys(&rhs_ty, list_elems);
                        }
                    } else if matches!(op, Some(AssignOp::Normal))
                        && let Expr::Index { lhs: recv, index } = &mod_info[*lhs]
                        && is_name_expr(mod_info, *recv, name)
                    {
                        dict_keys.push(self.infer_expr(file, *index).widen());
                        dict_vals.push(self.infer_expr(file, *rhs).widen());
                    }
                }
                Stmt::If {
                    if_stmts,
                    elif_or_else_stmts,
                    ..
                } => {
                    self.collect_empty_container_mutations(
                        file, mod_info, if_stmts, name, is_list, list_elems, dict_keys, dict_vals,
                    );
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_empty_container_mutations(
                                file,
                                mod_info,
                                &[*elif_stmt],
                                name,
                                is_list,
                                list_elems,
                                dict_keys,
                                dict_vals,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_empty_container_mutations(
                                file, mod_info, else_stmts, name, is_list, list_elems, dict_keys,
                                dict_vals,
                            );
                        }
                        None => {}
                    }
                }
                Stmt::For { stmts, .. } => {
                    self.collect_empty_container_mutations(
                        file, mod_info, stmts, name, is_list, list_elems, dict_keys, dict_vals,
                    );
                }
                Stmt::Def { .. } => {}
                _ => {}
            }
        }
    }

    pub(super) fn get_common_type(
        &mut self,
        file: File,
        mut exprs: impl Iterator<Item = ExprId>,
        default: Ty,
    ) -> Ty {
        let Some(first) = exprs.next() else {
            return default;
        };
        let mut acc = self.infer_expr(file, first).normalize();
        for expr in exprs {
            let ty = self.infer_expr(file, expr).normalize();
            let Some(merged) = Ty::merge_compatible_container(&acc, &ty) else {
                return default;
            };
            acc = merged;
        }
        acc
    }

    pub(super) fn infer_dict_method_ret_ty(
        &self,
        receiver_ty: &Ty,
        method: &str,
        args: &[Argument],
        arg_tys: &[Ty],
    ) -> Option<Ty> {
        let TyKind::Dict(key_ty, value_ty, known_keys) = receiver_ty.kind() else {
            return None;
        };
        match method {
            "copy" => Some(Ty::dict(
                key_ty.clone(),
                value_ty.clone(),
                known_keys.clone(),
            )),
            "get" | "pop" | "setdefault" => {
                let first_arg_ty = matches!(args.first(), Some(Argument::Simple { .. }))
                    .then(|| arg_tys.first())
                    .flatten();
                let second_arg_ty = matches!(args.get(1), Some(Argument::Simple { .. }))
                    .then(|| arg_tys.get(1))
                    .flatten();

                let key_val_ty = first_arg_ty
                    .and_then(|ty| match ty.kind() {
                        TyKind::String(Some(s)) => known_keys.as_ref().and_then(|lit| {
                            lit.known_keys
                                .iter()
                                .find(|(k, _)| k == s)
                                .and_then(|(_, v)| (!v.is_unknown()).then(|| v.widen()))
                        }),
                        _ => None,
                    })
                    .or_else(|| {
                        (!value_ty.is_unknown() && !value_ty.is_any()).then(|| value_ty.widen())
                    });

                let result = if let Some(def_ty) = second_arg_ty {
                    let d = def_ty.widen();
                    match key_val_ty {
                        Some(kv) if d.is_unknown() || d.is_any() => kv,
                        Some(kv) if matches!(d.kind(), TyKind::None) => {
                            Ty::union([kv, self.none_ty()].into_iter())
                        }
                        Some(kv) if assign_tys(self.db, &d, &kv) => kv,
                        Some(kv) => Ty::union([kv, d].into_iter()),
                        None if !d.is_unknown()
                            && !d.is_any()
                            && !matches!(d.kind(), TyKind::None) =>
                        {
                            d
                        }
                        None => self.unknown_ty(),
                    }
                } else if method == "pop" {
                    key_val_ty.unwrap_or_else(|| value_ty.clone())
                } else {
                    key_val_ty.map_or_else(
                        || value_ty.clone(),
                        |kv| Ty::union([kv, self.none_ty()].into_iter()),
                    )
                };
                Some(result)
            }
            _ => None,
        }
    }
}
pub(super) fn try_eval_dict_merge_call(
    db: &dyn crate::Db,
    call_file: File,
    def: &FunctionDef,
    args: &[Argument],
    arg_tys: &[Ty],
) -> Option<Ty> {
    let has_dict_or_kw = args.iter().zip(arg_tys.iter()).any(|(arg, ty)| {
        matches!(arg, Argument::Keyword { .. }) || matches!(ty.kind(), TyKind::Dict(_, _, _))
    });
    if !has_dict_or_kw {
        return None;
    }
    let stmt = def.stmt(db)?;
    let def_file = def.func().file(db);
    let mod_info = module(db, def_file);
    let mut args_param: Option<&Name> = None;
    let mut kwargs_param: Option<&Name> = None;
    for param_id in def.func().params(db) {
        match &mod_info[*param_id] {
            Param::ArgsList { name, .. } if args_param.is_none() && !name.is_missing() => {
                args_param = Some(name);
            }
            Param::KwargsDict { name, .. } if kwargs_param.is_none() && !name.is_missing() => {
                kwargs_param = Some(name);
            }
            _ => return None,
        }
    }
    let args_param = args_param?;
    let Stmt::Def { stmts, .. } = &mod_info[stmt.value] else {
        return None;
    };

    let mut result_name: Option<&Name> = None;
    let mut saw_args_loop = false;
    let mut saw_kwargs_update = false;
    let mut saw_return = false;

    let is_update_call = |expr_id: ExprId, recv_name: &Name, arg_name: &Name| -> bool {
        let Expr::Call { callee, args } = &mod_info[expr_id] else {
            return false;
        };
        let Expr::Dot { expr: recv, field } = &mod_info[*callee] else {
            return false;
        };
        field.as_str() == "update"
            && is_name_expr(mod_info, *recv, recv_name)
            && matches!(args.as_ref(), [Argument::Simple { expr }] if is_name_expr(mod_info, *expr, arg_name))
    };

    for stmt_id in stmts {
        match &mod_info[*stmt_id] {
            Stmt::Assign {
                lhs,
                rhs,
                op: Some(AssignOp::Normal),
                ..
            } if result_name.is_none()
                && matches!(&mod_info[*rhs], Expr::Dict { entries } if entries.is_empty()) =>
            {
                if let Expr::Name { name } = &mod_info[*lhs] {
                    result_name = Some(name);
                } else {
                    return None;
                }
            }
            Stmt::For {
                iterable,
                targets,
                stmts: body,
            } => {
                let res = result_name?;
                if !is_name_expr(mod_info, *iterable, args_param) {
                    return None;
                }
                let [target] = targets.as_ref() else {
                    return None;
                };
                let Expr::Name { name: loop_var } = &mod_info[*target] else {
                    return None;
                };
                let [Stmt::Expr { expr }] = body
                    .iter()
                    .map(|id| &mod_info[*id])
                    .collect::<Vec<_>>()
                    .as_slice()
                else {
                    return None;
                };
                if !is_update_call(*expr, res, loop_var) {
                    return None;
                }
                saw_args_loop = true;
            }
            Stmt::Expr { expr }
                if matches!(
                    &mod_info[*expr],
                    Expr::Literal {
                        literal: Literal::String(_)
                    }
                ) => {}
            Stmt::Expr { expr } => {
                let res = result_name?;
                let kw = kwargs_param?;
                if saw_args_loop && is_update_call(*expr, res, kw) {
                    saw_kwargs_update = true;
                } else {
                    return None;
                }
            }
            Stmt::Return { expr: Some(expr) } => {
                let res = result_name?;
                if is_name_expr(mod_info, *expr, res) {
                    saw_return = true;
                } else {
                    return None;
                }
            }
            Stmt::Pass => {}
            _ => return None,
        }
    }

    if !(saw_args_loop && saw_return) {
        return None;
    }
    if kwargs_param.is_some()
        && !saw_kwargs_update
        && args.iter().any(|a| matches!(a, Argument::Keyword { .. }))
    {
        return None;
    }

    let mapped_tys: Vec<Ty> = args
        .iter()
        .zip(arg_tys.iter())
        .map(|(arg, ty)| match arg {
            Argument::Keyword { expr, .. } => keyword_arg_name_ptr(db, call_file, *expr)
                .map_or_else(|| ty.clone(), |src| with_attr_source(ty.clone(), src)),
            _ => ty.clone(),
        })
        .collect();
    Some(crate::typeck::intrinsics::merge_dict_call_args(
        db,
        args.iter().zip(mapped_tys.iter()),
    ))
}

pub(super) fn merge_dict_literals(
    lhs: Option<&Arc<DictLiteral>>,
    rhs: Option<&Arc<DictLiteral>>,
) -> Option<Arc<DictLiteral>> {
    if lhs.is_none() && rhs.is_none() {
        return None;
    }
    let mut known_keys: Vec<(InternedString, Ty)> = Vec::new();
    let mut insert_or_replace = |k: InternedString, v: Ty| {
        if let Some((_, existing)) = known_keys.iter_mut().find(|(ek, _)| *ek == k) {
            *existing = v;
        } else {
            known_keys.push((k, v));
        }
    };
    if let Some(lhs) = lhs {
        for (k, v) in &lhs.known_keys {
            insert_or_replace(*k, v.clone());
        }
    }
    if let Some(rhs) = rhs {
        for (k, v) in &rhs.known_keys {
            insert_or_replace(*k, v.clone());
        }
    }
    let expr = rhs
        .as_ref()
        .and_then(|l| l.expr)
        .or_else(|| lhs.as_ref().and_then(|l| l.expr));
    Some(Arc::new(DictLiteral {
        expr,
        known_keys: known_keys.into_boxed_slice(),
    }))
}
