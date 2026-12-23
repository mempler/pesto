//! Collect value and per-key evidence from direct uses of the dictionary.

use either::Either;
use pesto_common::File;
use pesto_syntax::ast::ArithAssignOp;
use pesto_syntax::ast::AssignOp;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::KwargsEvidence;
use super::insert_known_key;
use super::syntax::is_kwargs_name;
use super::syntax::literal_string_from_expr;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::infer::parameters::ParamArgKey;
use crate::typeck::infer::parameters::infer_param_from_add_operand;
use crate::typeck::infer::parameters::infer_param_from_binary_op;
use crate::typeck::infer::parameters::is_concrete_ty;
use crate::typeck::infer::parameters::is_name_expr;

impl TyContext<'_> {
    pub(super) fn collect_kwargs_body_usage(
        &mut self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
        aliases: &FxHashSet<Name>,
        explicit_ret_val_ty: Option<&Ty>,
        evidence: &mut KwargsEvidence,
    ) {
        for stmt_id in stmts {
            match &module[*stmt_id] {
                Stmt::Assign { lhs, rhs, .. } => {
                    if let Expr::Index { lhs: recv, index } = &module[*lhs]
                        && is_kwargs_name(*recv, module, aliases)
                        && let Some(key) = literal_string_from_expr(self.db, module, *index)
                        && !self.expr_references_active_param(file, module, *rhs)
                    {
                        let rhs_ty = self.infer_expr(file, *rhs).widen();
                        insert_known_key(self.db, &mut evidence.known_keys, key, rhs_ty.clone());
                        if !evidence.heterogeneous {
                            evidence.values.push(rhs_ty);
                        }
                    }
                    self.collect_kwargs_body_usage_expr(file, module, *rhs, aliases, evidence);
                }
                Stmt::Expr { expr } => {
                    self.collect_kwargs_body_usage_expr(file, module, *expr, aliases, evidence);
                }
                Stmt::Return { expr: Some(expr) } => {
                    if is_kwargs_name(*expr, module, aliases)
                        && let Some(ret_v) = explicit_ret_val_ty
                    {
                        evidence.constraints.push(ret_v.clone());
                    }
                    self.collect_kwargs_body_usage_expr(file, module, *expr, aliases, evidence);
                }
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    self.collect_kwargs_body_usage_expr(file, module, *test, aliases, evidence);
                    self.collect_kwargs_body_usage(
                        file,
                        module,
                        if_stmts,
                        aliases,
                        explicit_ret_val_ty,
                        evidence,
                    );
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_kwargs_body_usage(
                                file,
                                module,
                                &[*elif_stmt],
                                aliases,
                                explicit_ret_val_ty,
                                evidence,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_kwargs_body_usage(
                                file,
                                module,
                                else_stmts,
                                aliases,
                                explicit_ret_val_ty,
                                evidence,
                            );
                        }
                        None => {}
                    }
                }
                Stmt::For {
                    iterable,
                    targets,
                    stmts: loop_stmts,
                } => {
                    if let Expr::Call { callee, args } = &module[*iterable]
                        && args.is_empty()
                        && let Expr::Dot { expr: recv, field } = &module[*callee]
                        && is_kwargs_name(*recv, module, aliases)
                    {
                        let val_target = match field.as_str() {
                            "values" => targets.first().and_then(|t| match &module[*t] {
                                Expr::Name { name } => Some(name.clone()),
                                _ => None,
                            }),
                            "items" => targets
                                .get(1)
                                .and_then(|t| match &module[*t] {
                                    Expr::Name { name } => Some(name.clone()),
                                    _ => None,
                                })
                                .or_else(|| {
                                    if targets.len() == 1
                                        && let Expr::Tuple { exprs } = &module[targets[0]]
                                        && let Some(second) = exprs.get(1)
                                        && let Expr::Name { name } = &module[*second]
                                    {
                                        Some(name.clone())
                                    } else {
                                        None
                                    }
                                }),
                            _ => None,
                        };
                        if let Some(v_name) = val_target
                            && !evidence.heterogeneous
                        {
                            self.collect_param_usage_tys(
                                file,
                                module,
                                &v_name,
                                false,
                                loop_stmts,
                                &mut evidence.values,
                            );
                            for loop_stmt in loop_stmts {
                                if let Stmt::Assign {
                                    lhs,
                                    rhs,
                                    op: Some(AssignOp::Arith(ArithAssignOp::Add)),
                                    ..
                                } = &module[*loop_stmt]
                                    && let Expr::Name { name: acc_name } = &module[*lhs]
                                    && is_name_expr(module, *rhs, &v_name)
                                    && let Some(init_rhs) =
                                        stmts.iter().take_while(|s| *s != stmt_id).find_map(|s| {
                                            if let Stmt::Assign {
                                                lhs: init_lhs,
                                                rhs: init_rhs,
                                                op: Some(AssignOp::Normal),
                                                ..
                                            } = &module[*s]
                                                && is_name_expr(module, *init_lhs, acc_name)
                                            {
                                                Some(*init_rhs)
                                            } else {
                                                None
                                            }
                                        })
                                    && !self.expr_references_active_param(file, module, init_rhs)
                                {
                                    let init_ty = self.infer_expr(file, init_rhs);
                                    if let Some(ty) = infer_param_from_add_operand(init_ty.kind()) {
                                        evidence.values.push(ty);
                                    }
                                }
                            }
                        }
                    } else {
                        self.collect_kwargs_body_usage_expr(
                            file, module, *iterable, aliases, evidence,
                        );
                    }
                    self.collect_kwargs_body_usage(
                        file,
                        module,
                        loop_stmts,
                        aliases,
                        explicit_ret_val_ty,
                        evidence,
                    );
                }
                // Do not descend into nested `def` bodies.
                _ => {}
            }
        }
    }

    fn collect_kwargs_body_usage_expr(
        &mut self,
        file: File,
        module: &crate::def::Module,
        expr: ExprId,
        aliases: &FxHashSet<Name>,
        evidence: &mut KwargsEvidence,
    ) {
        let kwargs_index_key = |e: ExprId| -> Option<&str> {
            if let Expr::Index { lhs, index } = &module[e]
                && is_kwargs_name(*lhs, module, aliases)
            {
                literal_string_from_expr(self.db, module, *index)
            } else {
                None
            }
        };

        match &module[expr] {
            Expr::Call { callee, args } => {
                if let Expr::Dot {
                    expr: receiver,
                    field,
                } = &module[*callee]
                {
                    if is_kwargs_name(*receiver, module, aliases) {
                        match field.as_str() {
                            "get" | "pop" | "setdefault" => {
                                if let Some(Argument::Simple { expr: key_expr }) = args.first()
                                    && let Some(key) =
                                        literal_string_from_expr(self.db, module, *key_expr)
                                {
                                    if let Some(Argument::Simple { expr: def_expr }) = args.get(1)
                                        && !self
                                            .expr_references_active_param(file, module, *def_expr)
                                    {
                                        let def_ty = self.infer_expr(file, *def_expr).widen();
                                        if !matches!(def_ty.kind(), TyKind::None)
                                            && is_concrete_ty(&def_ty)
                                        {
                                            insert_known_key(
                                                self.db,
                                                &mut evidence.known_keys,
                                                key,
                                                def_ty.clone(),
                                            );
                                            if !evidence.heterogeneous {
                                                evidence.values.push(def_ty);
                                            }
                                        } else {
                                            insert_known_key(
                                                self.db,
                                                &mut evidence.known_keys,
                                                key,
                                                self.unknown_ty(),
                                            );
                                        }
                                    } else {
                                        insert_known_key(
                                            self.db,
                                            &mut evidence.known_keys,
                                            key,
                                            self.unknown_ty(),
                                        );
                                    }
                                }
                            }
                            "update" => {
                                if let Some(Argument::Simple { expr: arg_expr }) = args.first()
                                    && !self.expr_references_active_param(file, module, *arg_expr)
                                {
                                    let arg_ty = self.infer_expr(file, *arg_expr);
                                    if let TyKind::Dict(_, dv, lit) = arg_ty.kind() {
                                        if !evidence.heterogeneous && is_concrete_ty(dv) {
                                            evidence.values.push(dv.widen());
                                        }
                                        if let Some(lit) = lit {
                                            for (k, v) in &lit.known_keys {
                                                insert_known_key(
                                                    self.db,
                                                    &mut evidence.known_keys,
                                                    k.value(self.db),
                                                    v.clone(),
                                                );
                                            }
                                        }
                                    }
                                }
                                for arg in args {
                                    if let Argument::Keyword {
                                        name,
                                        expr: val_expr,
                                    } = arg
                                        && !name.is_missing()
                                        && !self
                                            .expr_references_active_param(file, module, *val_expr)
                                    {
                                        let v_ty = self.infer_expr(file, *val_expr).widen();
                                        insert_known_key(
                                            self.db,
                                            &mut evidence.known_keys,
                                            name.as_str(),
                                            v_ty.clone(),
                                        );
                                        if !evidence.heterogeneous {
                                            evidence.values.push(v_ty);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else if let Some(key) = kwargs_index_key(*receiver)
                        && let Some(ty) =
                            self.infer_param_from_method_call(file, module, field.as_str(), args)
                    {
                        insert_known_key(self.db, &mut evidence.known_keys, key, ty);
                    }
                }

                // Argument forwarding: `take_dict(kwargs)` or `take_int(kwargs["x"])`.
                if !self.expr_references_active_param(file, module, *callee) {
                    let mut pos_idx = 0usize;
                    let mut can_pos = true;
                    let mut forwarded_whole: SmallVec<[ParamArgKey<'_>; 2]> = SmallVec::new();
                    let mut forwarded_keys: SmallVec<[(ParamArgKey<'_>, &str); 2]> =
                        SmallVec::new();
                    for arg in args {
                        match arg {
                            Argument::Simple { expr: arg_expr } => {
                                if can_pos {
                                    if is_kwargs_name(*arg_expr, module, aliases) {
                                        forwarded_whole.push(ParamArgKey::Positional(pos_idx));
                                    } else if let Some(key) = kwargs_index_key(*arg_expr) {
                                        forwarded_keys
                                            .push((ParamArgKey::Positional(pos_idx), key));
                                    }
                                }
                                pos_idx += 1;
                            }
                            Argument::Keyword {
                                name: kw,
                                expr: arg_expr,
                            } => {
                                can_pos = false;
                                if is_kwargs_name(*arg_expr, module, aliases) {
                                    forwarded_whole.push(ParamArgKey::Keyword(kw));
                                } else if let Some(key) = kwargs_index_key(*arg_expr) {
                                    forwarded_keys.push((ParamArgKey::Keyword(kw), key));
                                }
                            }
                            Argument::UnpackedList { .. } | Argument::UnpackedDict { .. } => {
                                can_pos = false;
                            }
                        }
                    }
                    if !forwarded_whole.is_empty() || !forwarded_keys.is_empty() {
                        let callee_ty = self.infer_expr(file, *callee);
                        for arg_key in forwarded_whole {
                            let mut visited = FxHashSet::default();
                            if let Some(expected_ty) = self.expected_param_ty_for_call(
                                &callee_ty,
                                arg_key,
                                0,
                                &mut visited,
                            ) && let TyKind::Dict(_, v, _) = expected_ty.kind()
                                && is_concrete_ty(v)
                            {
                                evidence.constraints.push(v.widen());
                            }
                        }
                        for (arg_key, key) in forwarded_keys {
                            let mut visited = FxHashSet::default();
                            if let Some(expected_ty) = self.expected_param_ty_for_call(
                                &callee_ty,
                                arg_key,
                                0,
                                &mut visited,
                            ) && is_concrete_ty(&expected_ty)
                            {
                                insert_known_key(
                                    self.db,
                                    &mut evidence.known_keys,
                                    key,
                                    expected_ty,
                                );
                            }
                        }
                    }
                }

                self.collect_kwargs_body_usage_expr(file, module, *callee, aliases, evidence);
                for arg in args {
                    let arg_expr = match arg {
                        Argument::Simple { expr }
                        | Argument::Keyword { expr, .. }
                        | Argument::UnpackedList { expr }
                        | Argument::UnpackedDict { expr } => *expr,
                    };
                    self.collect_kwargs_body_usage_expr(file, module, arg_expr, aliases, evidence);
                }
            }
            Expr::Binary {
                lhs,
                rhs,
                op: Some(op),
            } => {
                if let Some(key) = kwargs_index_key(*lhs)
                    && !self.expr_references_active_param(file, module, *rhs)
                {
                    let rhs_ty = self.infer_expr(file, *rhs);
                    if let Some(ty) =
                        infer_param_from_binary_op(op.clone(), true, rhs_ty.kind(), self.db)
                    {
                        insert_known_key(self.db, &mut evidence.known_keys, key, ty);
                    }
                } else if let Some(key) = kwargs_index_key(*rhs)
                    && !self.expr_references_active_param(file, module, *lhs)
                {
                    let lhs_ty = self.infer_expr(file, *lhs);
                    if let Some(ty) =
                        infer_param_from_binary_op(op.clone(), false, lhs_ty.kind(), self.db)
                    {
                        insert_known_key(self.db, &mut evidence.known_keys, key, ty);
                    }
                }
                self.collect_kwargs_body_usage_expr(file, module, *lhs, aliases, evidence);
                self.collect_kwargs_body_usage_expr(file, module, *rhs, aliases, evidence);
            }
            Expr::Lambda { .. } => {}
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.collect_kwargs_body_usage_expr(file, module, child, aliases, evidence);
                }
            }
        }
    }
}
