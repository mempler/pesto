//! Forwarded keyword arguments, known dictionary keys, validation and rule attribute
//! sources.

use std::sync::Arc;

use either::Either;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::ArithAssignOp;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::BinaryOp;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::parameters::ParamArgKey;
use super::parameters::infer_param_from_add_operand;
use super::parameters::infer_param_from_binary_op;
use super::parameters::is_concrete_ty;
use super::parameters::is_name_expr;
use super::parameters::merge_inferred_param_ty;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::InternedString;
use crate::def::Literal;
use crate::def::Param;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::resolver::Resolver;
use crate::def::scope::FunctionDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::display::DisplayWithDb;
use crate::module;
use crate::source_map;
use crate::typeck::Attribute;
use crate::typeck::DictLiteral;
use crate::typeck::Provider;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::builtins::BuiltinFunctionParam;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::resolve_builtin_type_ref;
use crate::typeck::resolve_builtin_type_ref_opt;
use crate::typeck::resolve_type_ref;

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

        let aliases = collect_kwargs_aliases(module, stmts, kw_name);
        let body_keys = collect_kwargs_body_keys(self.db, module, stmts, kw_name);
        let mut known_keys: Vec<(InternedString, Ty)> = Vec::new();
        let mut body_val_tys: Vec<Ty> = Vec::new();
        let mut constrained_val_tys: Vec<Ty> = Vec::new();
        let mut has_heterogeneous_forwarding = false;

        // (a) Forwarded callees.
        let mut visited_stmts = FxHashSet::default();
        visited_stmts.insert(InFile {
            file,
            value: stmt_id,
        });
        let mut forward_calls = Vec::new();
        collect_kwargs_forwarding_calls_stmts(module, stmts, &aliases, &mut forward_calls);
        for call in &forward_calls {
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
                &mut known_keys,
                &mut body_val_tys,
                &mut has_heterogeneous_forwarding,
            );
        }

        // (b) Direct body usages of kwargs.
        self.collect_kwargs_body_usage(
            file,
            module,
            stmts,
            &aliases,
            explicit_ret_val_ty.as_ref(),
            has_heterogeneous_forwarding,
            &mut known_keys,
            &mut body_val_tys,
            &mut constrained_val_tys,
        );

        let concrete_body_vals: Vec<Ty> = body_val_tys
            .into_iter()
            .filter_map(|t| {
                let w = t.widen();
                (!matches!(
                    w.kind(),
                    TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never | TyKind::None
                ))
                .then_some(w)
            })
            .collect();

        let concrete_constrained_vals: Vec<Ty> = constrained_val_tys
            .into_iter()
            .filter_map(|t| {
                let w = t.widen();
                (!matches!(
                    w.kind(),
                    TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never | TyKind::None
                ))
                .then_some(w)
            })
            .collect();

        // (c) Call-site fallback when not heterogeneous forwarding and body yielded no value type.
        let val_candidates = if !concrete_constrained_vals.is_empty() {
            concrete_constrained_vals
        } else if has_heterogeneous_forwarding {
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

    #[expect(clippy::too_many_arguments)]
    fn collect_forwarded_kwargs_info(
        &mut self,
        callee_ty: &Ty,
        own_param_names: &FxHashSet<Name>,
        explicit_kws: &[Name],
        accessed_keys: &FxHashSet<Name>,
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
        known_keys: &mut Vec<(InternedString, Ty)>,
        val_tys: &mut Vec<Ty>,
        has_heterogeneous_forwarding: &mut bool,
    ) {
        let should_skip = |name: &Name| {
            own_param_names.contains(name)
                || (explicit_kws.contains(name) && !accessed_keys.contains(name))
        };
        let db = self.db;
        match callee_ty.kind() {
            TyKind::Rule(rule) => {
                *has_heterogeneous_forwarding = true;
                for (name, attr) in rule.attrs(db) {
                    if !should_skip(name) {
                        insert_known_key(db, known_keys, name.as_str(), attr.expected_ty(db));
                    }
                }
            }
            TyKind::Macro(makro) => {
                *has_heterogeneous_forwarding = true;
                for (name, attr) in makro.attrs() {
                    if !should_skip(name) {
                        insert_known_key(db, known_keys, name.as_str(), attr.expected_ty(db));
                    }
                }
            }
            TyKind::Tag(tag) => {
                *has_heterogeneous_forwarding = true;
                for data in tag.attrs.iter().flat_map(|a| a.iter()) {
                    if !should_skip(&data.name) {
                        insert_known_key(
                            db,
                            known_keys,
                            data.name.as_str(),
                            data.attr.expected_ty(db),
                        );
                    }
                }
            }
            TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                *has_heterogeneous_forwarding = true;
                match provider {
                    Provider::Builtin(bp) => {
                        for p in bp.params(db) {
                            let name = p.name();
                            if !name.is_missing() && !should_skip(&name) {
                                let ty = resolve_builtin_type_ref_opt(db, p.type_ref());
                                insert_known_key(db, known_keys, name.as_str(), ty);
                            }
                        }
                    }
                    Provider::Custom(cp) => {
                        if let Some(fields) = &cp.fields {
                            for field in &fields.fields {
                                if !field.name.is_missing() && !should_skip(&field.name) {
                                    insert_known_key(
                                        db,
                                        known_keys,
                                        field.name.as_str(),
                                        self.unknown_ty(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            TyKind::BuiltinFunction(bf) => {
                let mut distinct_tys: SmallVec<[Ty; 4]> = SmallVec::new();
                for p in bf.params(db) {
                    match p {
                        BuiltinFunctionParam::Simple { name, type_ref, .. } => {
                            if !name.is_missing() && !should_skip(name) {
                                let ty = resolve_builtin_type_ref(db, type_ref).0.widen();
                                insert_known_key(db, known_keys, name.as_str(), ty.clone());
                                if is_concrete_ty(&ty)
                                    && !distinct_tys.iter().any(|t| Ty::eq(t, &ty))
                                {
                                    distinct_tys.push(ty);
                                }
                            }
                        }
                        BuiltinFunctionParam::KwargsDict { type_ref, .. } => {
                            let ty = resolve_builtin_type_ref(db, type_ref).0.widen();
                            if is_concrete_ty(&ty) {
                                val_tys.push(ty);
                            }
                        }
                        BuiltinFunctionParam::ArgsList { .. } => {}
                    }
                }
                if distinct_tys.len() > 1 {
                    *has_heterogeneous_forwarding = true;
                } else if let Some(ty) = distinct_tys.into_iter().next() {
                    val_tys.push(ty);
                }
            }
            TyKind::IntrinsicFunction(ifn, subst) => {
                for p in ifn.params(db) {
                    if let IntrinsicFunctionParam::Keyword { name, ty, .. } = p
                        && !should_skip(name)
                    {
                        let ty = ty.substitute(&subst.args).widen();
                        insert_known_key(db, known_keys, name.as_str(), ty);
                    }
                }
            }
            TyKind::Function(callee_def) => {
                if depth >= 4 {
                    return;
                }
                let Some(stmt) = callee_def.stmt() else {
                    return;
                };
                if !visited_stmts.insert(stmt) {
                    return;
                }
                let callee_file = callee_def.func().file(db);
                let callee_mod = module(db, callee_file);
                let mut distinct_tys: SmallVec<[Ty; 4]> = SmallVec::new();
                for &pid in callee_def.func().params(db) {
                    match &callee_mod[pid] {
                        Param::Simple { name, .. } => {
                            if !name.is_missing() && !should_skip(name) {
                                let ty = self.infer_param(callee_file, pid).widen();
                                insert_known_key(db, known_keys, name.as_str(), ty.clone());
                                if is_concrete_ty(&ty)
                                    && !distinct_tys.iter().any(|t| Ty::eq(t, &ty))
                                {
                                    distinct_tys.push(ty);
                                }
                            }
                        }
                        Param::KwargsDict { name, .. } => {
                            if !name.is_missing() {
                                let kw_ty = self.infer_param(callee_file, pid);
                                if let TyKind::Dict(_, v, lit) = kw_ty.kind() {
                                    if is_concrete_ty(v) {
                                        val_tys.push(v.widen());
                                    }
                                    if let Some(lit) = lit {
                                        for (k, kv) in &lit.known_keys {
                                            let kn = Name::from_str(k.value(db));
                                            if !should_skip(&kn) {
                                                insert_known_key(
                                                    db,
                                                    known_keys,
                                                    k.value(db),
                                                    kv.clone(),
                                                );
                                            }
                                        }
                                    }
                                }
                                if let Stmt::Def { stmts, .. } = &callee_mod[stmt.value] {
                                    let mut inner_calls = Vec::new();
                                    collect_kwargs_forwarding_calls(
                                        callee_mod,
                                        stmts,
                                        name,
                                        &mut inner_calls,
                                    );
                                    for ic in &inner_calls {
                                        if self.expr_references_active_param(
                                            callee_file,
                                            callee_mod,
                                            ic.callee,
                                        ) {
                                            continue;
                                        }
                                        let ic_ty = self.infer_expr(callee_file, ic.callee);
                                        let mut merged_explicit: SmallVec<[Name; 4]> =
                                            explicit_kws.iter().cloned().collect();
                                        for ek in &ic.explicit_kws {
                                            if !merged_explicit.contains(ek) {
                                                merged_explicit.push(ek.clone());
                                            }
                                        }
                                        self.collect_forwarded_kwargs_info(
                                            &ic_ty,
                                            own_param_names,
                                            &merged_explicit,
                                            accessed_keys,
                                            depth + 1,
                                            visited_stmts,
                                            known_keys,
                                            val_tys,
                                            has_heterogeneous_forwarding,
                                        );
                                    }
                                }
                            }
                        }
                        Param::ArgsList { .. } => {}
                    }
                }
                if distinct_tys.len() > 1 {
                    *has_heterogeneous_forwarding = true;
                } else if let Some(ty) = distinct_tys.into_iter().next() {
                    val_tys.push(ty);
                }
            }
            _ => {}
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_kwargs_body_usage(
        &mut self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
        aliases: &FxHashSet<Name>,
        explicit_ret_val_ty: Option<&Ty>,
        has_heterogeneous_forwarding: bool,
        known_keys: &mut Vec<(InternedString, Ty)>,
        body_val_tys: &mut Vec<Ty>,
        constrained_val_tys: &mut Vec<Ty>,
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
                        insert_known_key(self.db, known_keys, key, rhs_ty.clone());
                        if !has_heterogeneous_forwarding {
                            body_val_tys.push(rhs_ty);
                        }
                    }
                    self.collect_kwargs_body_usage_expr(
                        file,
                        module,
                        *rhs,
                        aliases,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                }
                Stmt::Expr { expr } => {
                    self.collect_kwargs_body_usage_expr(
                        file,
                        module,
                        *expr,
                        aliases,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                }
                Stmt::Return { expr: Some(expr) } => {
                    if is_kwargs_name(*expr, module, aliases)
                        && let Some(ret_v) = explicit_ret_val_ty
                    {
                        constrained_val_tys.push(ret_v.clone());
                    }
                    self.collect_kwargs_body_usage_expr(
                        file,
                        module,
                        *expr,
                        aliases,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                }
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    self.collect_kwargs_body_usage_expr(
                        file,
                        module,
                        *test,
                        aliases,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                    self.collect_kwargs_body_usage(
                        file,
                        module,
                        if_stmts,
                        aliases,
                        explicit_ret_val_ty,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_kwargs_body_usage(
                                file,
                                module,
                                &[*elif_stmt],
                                aliases,
                                explicit_ret_val_ty,
                                has_heterogeneous_forwarding,
                                known_keys,
                                body_val_tys,
                                constrained_val_tys,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_kwargs_body_usage(
                                file,
                                module,
                                else_stmts,
                                aliases,
                                explicit_ret_val_ty,
                                has_heterogeneous_forwarding,
                                known_keys,
                                body_val_tys,
                                constrained_val_tys,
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
                            && !has_heterogeneous_forwarding
                        {
                            self.collect_param_usage_tys(
                                file,
                                module,
                                &v_name,
                                false,
                                loop_stmts,
                                body_val_tys,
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
                                        body_val_tys.push(ty);
                                    }
                                }
                            }
                        }
                    } else {
                        self.collect_kwargs_body_usage_expr(
                            file,
                            module,
                            *iterable,
                            aliases,
                            has_heterogeneous_forwarding,
                            known_keys,
                            body_val_tys,
                            constrained_val_tys,
                        );
                    }
                    self.collect_kwargs_body_usage(
                        file,
                        module,
                        loop_stmts,
                        aliases,
                        explicit_ret_val_ty,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                }
                // Do not descend into nested `def` bodies.
                _ => {}
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_kwargs_body_usage_expr(
        &mut self,
        file: File,
        module: &crate::def::Module,
        expr: ExprId,
        aliases: &FxHashSet<Name>,
        has_heterogeneous_forwarding: bool,
        known_keys: &mut Vec<(InternedString, Ty)>,
        body_val_tys: &mut Vec<Ty>,
        constrained_val_tys: &mut Vec<Ty>,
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
                                                known_keys,
                                                key,
                                                def_ty.clone(),
                                            );
                                            if !has_heterogeneous_forwarding {
                                                body_val_tys.push(def_ty);
                                            }
                                        } else {
                                            insert_known_key(
                                                self.db,
                                                known_keys,
                                                key,
                                                self.unknown_ty(),
                                            );
                                        }
                                    } else {
                                        insert_known_key(
                                            self.db,
                                            known_keys,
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
                                        if !has_heterogeneous_forwarding && is_concrete_ty(dv) {
                                            body_val_tys.push(dv.widen());
                                        }
                                        if let Some(lit) = lit {
                                            for (k, v) in &lit.known_keys {
                                                insert_known_key(
                                                    self.db,
                                                    known_keys,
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
                                            known_keys,
                                            name.as_str(),
                                            v_ty.clone(),
                                        );
                                        if !has_heterogeneous_forwarding {
                                            body_val_tys.push(v_ty);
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
                        insert_known_key(self.db, known_keys, key, ty);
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
                                constrained_val_tys.push(v.widen());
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
                                insert_known_key(self.db, known_keys, key, expected_ty);
                            }
                        }
                    }
                }

                self.collect_kwargs_body_usage_expr(
                    file,
                    module,
                    *callee,
                    aliases,
                    has_heterogeneous_forwarding,
                    known_keys,
                    body_val_tys,
                    constrained_val_tys,
                );
                for arg in args {
                    let arg_expr = match arg {
                        Argument::Simple { expr }
                        | Argument::Keyword { expr, .. }
                        | Argument::UnpackedList { expr }
                        | Argument::UnpackedDict { expr } => *expr,
                    };
                    self.collect_kwargs_body_usage_expr(
                        file,
                        module,
                        arg_expr,
                        aliases,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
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
                        insert_known_key(self.db, known_keys, key, ty);
                    }
                } else if let Some(key) = kwargs_index_key(*rhs)
                    && !self.expr_references_active_param(file, module, *lhs)
                {
                    let lhs_ty = self.infer_expr(file, *lhs);
                    if let Some(ty) =
                        infer_param_from_binary_op(op.clone(), false, lhs_ty.kind(), self.db)
                    {
                        insert_known_key(self.db, known_keys, key, ty);
                    }
                }
                self.collect_kwargs_body_usage_expr(
                    file,
                    module,
                    *lhs,
                    aliases,
                    has_heterogeneous_forwarding,
                    known_keys,
                    body_val_tys,
                    constrained_val_tys,
                );
                self.collect_kwargs_body_usage_expr(
                    file,
                    module,
                    *rhs,
                    aliases,
                    has_heterogeneous_forwarding,
                    known_keys,
                    body_val_tys,
                    constrained_val_tys,
                );
            }
            Expr::Lambda { .. } => {}
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.collect_kwargs_body_usage_expr(
                        file,
                        module,
                        child,
                        aliases,
                        has_heterogeneous_forwarding,
                        known_keys,
                        body_val_tys,
                        constrained_val_tys,
                    );
                }
            }
        }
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
        let Stmt::Def { func, .. } = &module[def_stmt_id] else {
            return;
        };
        let func_name = func.name(self.db);
        if func_name.is_missing() {
            return;
        }
        let mut kw_args = Vec::new();
        let mut unpacked_args = Vec::new();
        self.collect_caller_kwargs_exprs_stmts(
            file,
            module,
            &module.top_level,
            def_stmt_id,
            &func_name,
            own_param_names,
            &mut kw_args,
            &mut unpacked_args,
        );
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
            if let TyKind::Dict(_, dv, lit) = ty.kind() {
                if is_concrete_ty(dv) && !matches!(dv.kind(), TyKind::None | TyKind::Never) {
                    out_val_tys.push(dv.widen());
                }
                if let Some(lit) = lit {
                    for (k, v) in &lit.known_keys {
                        insert_known_key(self.db, known_keys, k.value(self.db), v.clone());
                    }
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_caller_kwargs_exprs_stmts(
        &self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
        target_stmt_id: StmtId,
        target_name: &Name,
        own_param_names: &FxHashSet<Name>,
        out_kw: &mut Vec<(Name, ExprId)>,
        out_unpacked: &mut Vec<ExprId>,
    ) {
        for stmt_id in stmts {
            if *stmt_id == target_stmt_id {
                continue;
            }
            match &module[*stmt_id] {
                Stmt::Def { stmts, .. } => {
                    self.collect_caller_kwargs_exprs_stmts(
                        file,
                        module,
                        stmts,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                }
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    self.collect_caller_kwargs_exprs_expr(
                        file,
                        module,
                        *test,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                    self.collect_caller_kwargs_exprs_stmts(
                        file,
                        module,
                        if_stmts,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_caller_kwargs_exprs_stmts(
                                file,
                                module,
                                &[*elif_stmt],
                                target_stmt_id,
                                target_name,
                                own_param_names,
                                out_kw,
                                out_unpacked,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_caller_kwargs_exprs_stmts(
                                file,
                                module,
                                else_stmts,
                                target_stmt_id,
                                target_name,
                                own_param_names,
                                out_kw,
                                out_unpacked,
                            );
                        }
                        None => {}
                    }
                }
                Stmt::For {
                    iterable, stmts, ..
                } => {
                    self.collect_caller_kwargs_exprs_expr(
                        file,
                        module,
                        *iterable,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                    self.collect_caller_kwargs_exprs_stmts(
                        file,
                        module,
                        stmts,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                }
                Stmt::Assign { rhs, .. } => {
                    self.collect_caller_kwargs_exprs_expr(
                        file,
                        module,
                        *rhs,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                }
                Stmt::Expr { expr } | Stmt::Return { expr: Some(expr) } => {
                    self.collect_caller_kwargs_exprs_expr(
                        file,
                        module,
                        *expr,
                        target_stmt_id,
                        target_name,
                        own_param_names,
                        out_kw,
                        out_unpacked,
                    );
                }
                _ => {}
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_caller_kwargs_exprs_expr(
        &self,
        file: File,
        module: &crate::def::Module,
        expr: ExprId,
        target_stmt_id: StmtId,
        target_name: &Name,
        own_param_names: &FxHashSet<Name>,
        out_kw: &mut Vec<(Name, ExprId)>,
        out_unpacked: &mut Vec<ExprId>,
    ) {
        if let Expr::Call { callee, args } = &module[expr]
            && let Expr::Name { name } = &module[*callee]
            && name == target_name
        {
            let resolver =
                Resolver::new_for_hir_execution_scope(self.db, file, ScopeHirId::Expr(*callee));
            let expr_scope = resolver.scope_for_hir_id(ScopeHirId::Expr(*callee));
            let matches_target = resolver.resolve_name(name).is_some_and(|(_, defs)| {
                for def in defs {
                    if expr_scope.is_some_and(|s| def.scope > s) {
                        continue;
                    }
                    return matches!(
                        &def.def,
                        ScopeDef::Function(FunctionDef::Def { stmt, .. })
                            if stmt.file == file && stmt.value == target_stmt_id
                    );
                }
                false
            });
            if matches_target {
                for arg in args {
                    match arg {
                        Argument::Keyword { name: kw, expr }
                            if !kw.is_missing() && !own_param_names.contains(kw) =>
                        {
                            out_kw.push((kw.clone(), *expr));
                        }
                        Argument::UnpackedDict { expr } => {
                            out_unpacked.push(*expr);
                        }
                        _ => {}
                    }
                }
            }
        }
        module[expr].walk_child_exprs(|child| {
            self.collect_caller_kwargs_exprs_expr(
                file,
                module,
                child,
                target_stmt_id,
                target_name,
                own_param_names,
                out_kw,
                out_unpacked,
            );
        });
    }

    pub(super) fn validate_unpacked_dict_arg(&mut self, file: File, expr: ExprId, arg_ty: &Ty) {
        if arg_ty.is_unknown()
            || arg_ty.is_any()
            || arg_ty.is_unbound()
            || matches!(arg_ty.kind(), TyKind::Never)
        {
            return;
        }
        let string_ty = self.string_ty();
        match arg_ty.kind() {
            TyKind::Dict(key_ty, _, _) => {
                if !assign_tys(self.db, key_ty, &string_ty) {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!(
                            "Unpacked dictionary keys must be of type \"string\", got \"{}\"",
                            key_ty.display(self.db).alt()
                        ),
                    );
                }
            }
            TyKind::Union(tys) => {
                if tys
                    .iter()
                    .any(|t| matches!(t.kind(), TyKind::Unknown | TyKind::Any | TyKind::Unbound))
                {
                    return;
                }
                let has_dict = tys
                    .iter()
                    .any(|t| matches!(t.kind(), TyKind::Dict(_, _, _)));
                if !has_dict {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!(
                            "Argument of type \"{}\" cannot be unpacked as keyword arguments; expected \"dict\"",
                            arg_ty.display(self.db).alt()
                        ),
                    );
                } else if tys.iter().all(|t| match t.kind() {
                    TyKind::Dict(k, _, _) => !assign_tys(self.db, k, &string_ty),
                    _ => true,
                }) && let Some(TyKind::Dict(bad_key, _, _)) =
                    tys.iter().find_map(|t| match t.kind() {
                        TyKind::Dict(_, _, _) => Some(t.kind()),
                        _ => None,
                    })
                {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!(
                            "Unpacked dictionary keys must be of type \"string\", got \"{}\"",
                            bad_key.display(self.db).alt()
                        ),
                    );
                }
            }
            _ => {
                self.add_expr_diagnostic_error(
                    file,
                    expr,
                    format!(
                        "Argument of type \"{}\" cannot be unpacked as keyword arguments; expected \"dict\"",
                        arg_ty.display(self.db).alt()
                    ),
                );
            }
        }
    }

    pub(super) fn validate_kwargs_dict_keyword_slot(
        &mut self,
        file: File,
        kw_expr: ExprId,
        slot_name: &Name,
        dict_ty: &Ty,
        expected_ty: &Ty,
    ) {
        if let TyKind::Dict(_, _, Some(lit)) = dict_ty.kind()
            && let Some((_, val_ty)) = lit
                .known_keys
                .iter()
                .find(|(k, _)| k.value(self.db).as_ref() == slot_name.as_str())
            && !assign_tys(self.db, val_ty, expected_ty)
        {
            self.add_expr_diagnostic_error(
                file,
                kw_expr,
                format!(
                    "Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"",
                    val_ty.display(self.db).alt(),
                    expected_ty.display(self.db).alt()
                ),
            );
        }
    }

    pub(super) fn validate_kwargs_dict_slot_provider(
        &mut self,
        file: File,
        kw_expr: ExprId,
        dict_ty: &Ty,
        param_ty: &Ty,
        named_slot_names: &[Name],
    ) {
        let TyKind::Dict(_, val_ty, lit) = dict_ty.kind() else {
            return;
        };
        if let Some(lit) = lit
            && !lit.known_keys.is_empty()
        {
            for (k, v) in &lit.known_keys {
                let key_str = k.value(self.db).as_ref();
                if named_slot_names.iter().any(|n| n.as_str() == key_str) {
                    continue;
                }
                if !assign_tys(self.db, v, param_ty) {
                    self.add_expr_diagnostic_error(
                        file,
                        kw_expr,
                        format!(
                            "Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"",
                            v.display(self.db).alt(),
                            param_ty.display(self.db).alt()
                        ),
                    );
                }
            }
        } else if !assign_tys(self.db, val_ty, param_ty) {
            self.add_expr_diagnostic_error(
                file,
                kw_expr,
                format!(
                    "Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"",
                    val_ty.display(self.db).alt(),
                    param_ty.display(self.db).alt()
                ),
            );
        }
    }

    pub(super) fn validate_unpacked_dict_extra_keys(
        &mut self,
        file: File,
        args: &[Argument],
        arg_tys: &[Ty],
        named_slot_names: &[Name],
    ) {
        let mod_info = module(self.db, file);
        for (arg, ty) in args.iter().zip(arg_tys.iter()) {
            let Argument::UnpackedDict { expr: kw_expr } = arg else {
                continue;
            };
            if !matches!(&mod_info[*kw_expr], Expr::Dict { .. }) {
                continue;
            }
            if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                for (k, _) in &lit.known_keys {
                    let key_str = k.value(self.db).as_ref();
                    if !named_slot_names.iter().any(|n| n.as_str() == key_str) {
                        self.add_expr_diagnostic_error(
                            file,
                            *kw_expr,
                            format!("Unexpected keyword argument \"{key_str}\""),
                        );
                    }
                }
            }
        }
    }

    /// At a rule call, None selects an optional attribute's default. Keep
    /// that convention out of the attribute's resolved type and ordinary
    /// function arguments, including parameters inferred from forwarding.
    pub(super) fn rule_argument_ty(&self, attr: &Attribute) -> Ty {
        let expected = attr.expected_ty(self.db);
        if self.shared_state.options.preview_diagnostics && !attr.mandatory {
            Ty::union([expected, self.none_ty()].into_iter())
        } else {
            expected
        }
    }

    pub(super) fn expected_strict_forwarded_kwarg_ty(
        &mut self,
        def: &FunctionDef,
        kw_name: &Name,
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
    ) -> Option<Ty> {
        if depth >= 4 {
            return None;
        }
        let stmt = def.stmt()?;
        if !visited_stmts.insert(stmt) {
            return None;
        }
        let db = self.db;
        let callee_file = def.func().file(db);
        let callee_mod = module(db, callee_file);
        let def_kw_name = def
            .func()
            .params(db)
            .iter()
            .find_map(|p| match &callee_mod[*p] {
                Param::KwargsDict { name, .. } if !name.is_missing() => Some(name.clone()),
                _ => None,
            })?;
        let Stmt::Def { stmts, .. } = &callee_mod[stmt.value] else {
            return None;
        };
        let body_keys = collect_kwargs_body_keys(db, callee_mod, stmts, &def_kw_name);
        if body_keys.mutated_keys.contains(kw_name) {
            return None;
        }
        let mut forward_calls = Vec::new();
        collect_kwargs_forwarding_calls(callee_mod, stmts, &def_kw_name, &mut forward_calls);
        let mut matched: SmallVec<[Ty; 2]> = SmallVec::new();
        for call in forward_calls {
            if call.explicit_kws.contains(kw_name) {
                continue;
            }
            let inner_ty = self.infer_expr(callee_file, call.callee);
            let strict_ty =
                match inner_ty.kind() {
                    TyKind::Rule(rule) => rule
                        .attrs(db)
                        .find(|(n, _)| *n == kw_name)
                        .map(|(_, attr)| self.rule_argument_ty(attr)),
                    TyKind::Macro(makro) => makro
                        .attrs()
                        .find(|(n, _)| *n == kw_name)
                        .map(|(_, a)| a.expected_ty(db)),
                    TyKind::Tag(tag) => tag
                        .attrs
                        .iter()
                        .flat_map(|a| a.iter())
                        .find(|d| d.name == *kw_name)
                        .map(|d| d.attr.expected_ty(db)),
                    TyKind::BuiltinFunction(bf) => bf.params(db).iter().find_map(|p| match p {
                        BuiltinFunctionParam::Simple { name, type_ref, .. } if name == kw_name => {
                            let ty = resolve_builtin_type_ref(db, type_ref).0;
                            is_concrete_ty(&ty).then_some(ty)
                        }
                        _ => None,
                    }),
                    TyKind::IntrinsicFunction(ifn, subst) => {
                        ifn.params(db).iter().find_map(|p| match p {
                            IntrinsicFunctionParam::Keyword { name, ty, .. } if name == kw_name => {
                                let ty = ty.substitute(&subst.args);
                                is_concrete_ty(&ty).then_some(ty)
                            }
                            _ => None,
                        })
                    }
                    TyKind::Function(inner_def) => {
                        let inner_file = inner_def.func().file(db);
                        let inner_mod = module(db, inner_file);
                        let direct = inner_def.func().params(db).iter().find_map(|&pid| {
                            match &inner_mod[pid] {
                                Param::Simple {
                                    name,
                                    type_ref: Some(tr),
                                    ..
                                } if name == kw_name => {
                                    let (ty, _) = resolve_type_ref(self, tr, inner_def.stmt());
                                    is_concrete_ty(&ty).then_some(ty)
                                }
                                _ => None,
                            }
                        });
                        direct.or_else(|| {
                            let has_direct_param = inner_def.func().params(db).iter().any(|&pid| {
                            matches!(&inner_mod[pid], Param::Simple { name, .. } if name == kw_name)
                        });
                            if has_direct_param {
                                None
                            } else {
                                self.expected_strict_forwarded_kwarg_ty(
                                    inner_def,
                                    kw_name,
                                    depth + 1,
                                    visited_stmts,
                                )
                            }
                        })
                    }
                    _ => None,
                };
            if let Some(ty) = strict_ty
                && is_concrete_ty(&ty)
            {
                matched.push(ty);
            }
        }
        // A wrapper may forward the same keyword to both a rule and a
        // typed function. A default on one destination only applies there.
        let requires_value = self.shared_state.options.preview_diagnostics
            && matched.len() > 1
            && matched
                .iter()
                .any(|ty| !assign_tys(db, &self.none_ty(), ty));
        (!matched.is_empty()).then(|| {
            let expected = Ty::union(matched.into_iter());
            if requires_value {
                expected.unwrap_optional().unwrap_or(expected)
            } else {
                expected
            }
        })
    }

    pub(crate) fn forwarded_kwargs_params(&mut self, def: &FunctionDef) -> Vec<(crate::Param, Ty)> {
        let mut out = Vec::new();
        let mut seen_names = FxHashSet::default();
        let mut visited_stmts = FxHashSet::default();
        let db = self.db;
        let file = def.func().file(db);
        let mod_info = module(db, file);
        for &pid in def.func().params(db) {
            if let Param::Simple { name, .. } = &mod_info[pid]
                && !name.is_missing()
            {
                seen_names.insert(name.clone());
            }
        }
        self.collect_forwarded_kwargs_params(
            def,
            &[],
            0,
            &mut visited_stmts,
            &mut seen_names,
            &mut out,
        );
        out
    }

    fn collect_params_with_tcx(&mut self, ty: &Ty) -> Vec<(crate::Param, Ty)> {
        let db = self.db;
        match ty.kind() {
            TyKind::Function(def) => {
                let file = def.func().file(db);
                def.func()
                    .params(db)
                    .iter()
                    .enumerate()
                    .map(|(index, param)| {
                        let pty = self.infer_param(file, *param);
                        (
                            crate::Param(crate::ParamInner::Param {
                                func: def.func(),
                                index,
                            }),
                            pty,
                        )
                    })
                    .collect()
            }
            TyKind::Subrule(subrule) => {
                let Some(impl_fn) = subrule.implementation.as_ref() else {
                    return Vec::new();
                };
                let func = impl_fn.func();
                let file = func.file(db);
                let mod_info = module(db, file);
                func.params(db)
                    .iter()
                    .enumerate()
                    .skip(1)
                    .filter_map(|(index, param)| {
                        if subrule.has_attr(mod_info[*param].name()) {
                            return None;
                        }
                        let pty = self.infer_param(file, *param);
                        Some((crate::Param(crate::ParamInner::Param { func, index }), pty))
                    })
                    .collect()
            }
            _ => ty.params(db).into_iter().flatten().collect(),
        }
    }

    fn collect_forwarded_kwargs_params(
        &mut self,
        def: &FunctionDef,
        parent_explicit_kws: &[Name],
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
        seen_names: &mut FxHashSet<Name>,
        out: &mut Vec<(crate::Param, Ty)>,
    ) {
        if depth >= 4 {
            return;
        }
        let Some(stmt) = def.stmt() else {
            return;
        };
        if !visited_stmts.insert(stmt) {
            return;
        }
        let db = self.db;
        let file = def.func().file(db);
        let mod_info = module(db, file);
        let Some(kw_name) = def
            .func()
            .params(db)
            .iter()
            .find_map(|p| match &mod_info[*p] {
                Param::KwargsDict { name, .. } if !name.is_missing() => Some(name.clone()),
                _ => None,
            })
        else {
            return;
        };
        let Stmt::Def { stmts, .. } = &mod_info[stmt.value] else {
            return;
        };
        let body_keys = collect_kwargs_body_keys(db, mod_info, stmts, &kw_name);
        let mut forward_calls = Vec::new();
        collect_kwargs_forwarding_calls(mod_info, stmts, &kw_name, &mut forward_calls);
        for call in forward_calls {
            let inner_ty = self.infer_expr(file, call.callee);
            let mut merged_explicit: SmallVec<[Name; 4]> =
                parent_explicit_kws.iter().cloned().collect();
            for ek in &call.explicit_kws {
                if !merged_explicit.contains(ek) {
                    merged_explicit.push(ek.clone());
                }
            }
            let params = self.collect_params_with_tcx(&inner_ty);
            if let TyKind::Function(inner_def) = inner_ty.kind() {
                for (param, ty) in params {
                    if param.is_args_list(db)
                        || param.is_kwargs_dict(db)
                        || param.is_positional_only(db)
                    {
                        continue;
                    }
                    let Some(name) = param.name(db).filter(|n| !n.is_missing()) else {
                        continue;
                    };
                    if call.explicit_kws.contains(&name) && !body_keys.accessed_keys.contains(&name)
                    {
                        continue;
                    }
                    if seen_names.insert(name) {
                        out.push((param, ty));
                    }
                }
                self.collect_forwarded_kwargs_params(
                    inner_def,
                    &merged_explicit,
                    depth + 1,
                    visited_stmts,
                    seen_names,
                    out,
                );
            } else {
                for (param, ty) in params {
                    if param.is_args_list(db)
                        || param.is_kwargs_dict(db)
                        || param.is_positional_only(db)
                    {
                        continue;
                    }
                    let Some(name) = param.name(db).filter(|n| !n.is_missing()) else {
                        continue;
                    };
                    if merged_explicit.contains(&name) && !body_keys.accessed_keys.contains(&name) {
                        continue;
                    }
                    if seen_names.insert(name) {
                        out.push((param, ty));
                    }
                }
            }
        }
    }

    pub(crate) fn forwarded_rule_attrs_sources(
        &mut self,
        def: &FunctionDef,
    ) -> Vec<InFile<ast::DictExpr>> {
        let mut out = Vec::new();
        let mut visited_stmts = FxHashSet::default();
        self.collect_forwarded_rule_attrs_sources(def, 0, &mut visited_stmts, &mut out);
        out
    }

    fn collect_forwarded_rule_attrs_sources(
        &mut self,
        def: &FunctionDef,
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
        out: &mut Vec<InFile<ast::DictExpr>>,
    ) {
        if depth >= 4 {
            return;
        }
        let Some(stmt) = def.stmt() else {
            return;
        };
        if !visited_stmts.insert(stmt) {
            return;
        }
        let db = self.db;
        let file = def.func().file(db);
        let mod_info = module(db, file);
        let Some(kw_name) = def
            .func()
            .params(db)
            .iter()
            .find_map(|p| match &mod_info[*p] {
                Param::KwargsDict { name, .. } if !name.is_missing() => Some(name.clone()),
                _ => None,
            })
        else {
            return;
        };
        let Stmt::Def { stmts, .. } = &mod_info[stmt.value] else {
            return;
        };
        let mut forward_calls = Vec::new();
        collect_kwargs_forwarding_calls(mod_info, stmts, &kw_name, &mut forward_calls);
        for call in forward_calls {
            let inner_ty = self.infer_expr(file, call.callee);
            let attrs_expr = match inner_ty.kind() {
                TyKind::Rule(rule) => rule.attrs.as_ref().and_then(|a| a.expr),
                TyKind::Macro(makro) => makro.attrs.as_ref().and_then(|a| a.expr),
                TyKind::Tag(tag) => tag.attrs_expr,
                TyKind::Function(inner_def) => {
                    self.collect_forwarded_rule_attrs_sources(
                        inner_def,
                        depth + 1,
                        visited_stmts,
                        out,
                    );
                    None
                }
                _ => None,
            };
            if let Some(attrs_expr) = attrs_expr
                && let Some(dict_node) = source_map(db, attrs_expr.file)
                    .expr_map_back
                    .get(&attrs_expr.value)
                    .and_then(|ptr| ptr.clone().cast::<ast::DictExpr>())
                    .and_then(|ptr| ptr.try_to_node(&parse(db, attrs_expr.file).syntax(db)))
            {
                out.push(InFile {
                    file: attrs_expr.file,
                    value: dict_node,
                });
            }
        }
    }
}
pub(super) struct ForwardedKwargsCall {
    pub(super) callee: ExprId,
    pub(super) explicit_kws: SmallVec<[Name; 4]>,
}

pub(super) struct KwargsBodyKeys {
    pub(super) accessed_keys: FxHashSet<Name>,
    mutated_keys: FxHashSet<Name>,
}

const MAX_KNOWN_KWARG_KEYS: usize = 256;

fn literal_string_from_expr<'a>(
    db: &'a dyn crate::Db,
    module: &crate::def::Module,
    expr: ExprId,
) -> Option<&'a str> {
    match &module[expr] {
        Expr::Literal {
            literal: Literal::String(s),
        } => Some(s.value(db)),
        _ => None,
    }
}

fn is_kwargs_name(expr: ExprId, module: &crate::def::Module, names: &FxHashSet<Name>) -> bool {
    matches!(&module[expr], Expr::Name { name } if names.contains(name))
}

fn collect_kwargs_aliases(
    module: &crate::def::Module,
    stmts: &[StmtId],
    kw_name: &Name,
) -> FxHashSet<Name> {
    let mut aliases = FxHashSet::default();
    aliases.insert(kw_name.clone());
    for _ in 0..2 {
        let mut added = false;
        collect_kwargs_aliases_stmts(module, stmts, &mut aliases, &mut added);
        if !added {
            break;
        }
    }
    aliases
}

fn collect_kwargs_aliases_stmts(
    module: &crate::def::Module,
    stmts: &[StmtId],
    aliases: &mut FxHashSet<Name>,
    added: &mut bool,
) {
    for stmt_id in stmts {
        match &module[*stmt_id] {
            Stmt::Assign {
                lhs,
                rhs,
                op: Some(AssignOp::Normal),
                ..
            } => {
                if let Expr::Name { name: lhs_name } = &module[*lhs]
                    && is_kwargs_copy_expr(module, *rhs, aliases)
                    && aliases.insert(lhs_name.clone())
                {
                    *added = true;
                }
            }
            Stmt::If {
                if_stmts,
                elif_or_else_stmts,
                ..
            } => {
                collect_kwargs_aliases_stmts(module, if_stmts, aliases, added);
                match elif_or_else_stmts {
                    Some(Either::Left(elif_stmt)) => {
                        collect_kwargs_aliases_stmts(module, &[*elif_stmt], aliases, added);
                    }
                    Some(Either::Right(else_stmts)) => {
                        collect_kwargs_aliases_stmts(module, else_stmts, aliases, added);
                    }
                    None => {}
                }
            }
            Stmt::For { stmts, .. } => {
                collect_kwargs_aliases_stmts(module, stmts, aliases, added);
            }
            _ => {}
        }
    }
}

fn is_kwargs_copy_expr(
    module: &crate::def::Module,
    expr: ExprId,
    aliases: &FxHashSet<Name>,
) -> bool {
    match &module[expr] {
        Expr::Name { name } => aliases.contains(name),
        Expr::Paren { expr } => is_kwargs_copy_expr(module, *expr, aliases),
        Expr::Call { callee, args } => {
            // `dict(kwargs)` or `dict(**kwargs)`
            if matches!(&module[*callee], Expr::Name { name } if name.as_str() == "dict")
                && args.len() == 1
            {
                return matches!(
                    &args[0],
                    Argument::Simple { expr } | Argument::UnpackedDict { expr }
                        if is_kwargs_name(*expr, module, aliases)
                );
            }
            // `kwargs.copy()`
            if let Expr::Dot {
                expr: receiver,
                field,
            } = &module[*callee]
                && field.as_str() == "copy"
                && args.is_empty()
            {
                return is_kwargs_name(*receiver, module, aliases);
            }
            false
        }
        _ => false,
    }
}

pub(super) fn collect_kwargs_forwarding_calls(
    module: &crate::def::Module,
    stmts: &[StmtId],
    kw_name: &Name,
    out: &mut Vec<ForwardedKwargsCall>,
) {
    let aliases = collect_kwargs_aliases(module, stmts, kw_name);
    collect_kwargs_forwarding_calls_stmts(module, stmts, &aliases, out);
}

fn collect_kwargs_forwarding_calls_stmts(
    module: &crate::def::Module,
    stmts: &[StmtId],
    aliases: &FxHashSet<Name>,
    out: &mut Vec<ForwardedKwargsCall>,
) {
    for stmt_id in stmts {
        match &module[*stmt_id] {
            Stmt::Expr { expr } | Stmt::Return { expr: Some(expr) } => {
                collect_kwargs_forwarding_calls_expr(module, *expr, aliases, out);
            }
            Stmt::Assign { rhs, .. } => {
                collect_kwargs_forwarding_calls_expr(module, *rhs, aliases, out);
            }
            Stmt::If {
                test,
                if_stmts,
                elif_or_else_stmts,
            } => {
                collect_kwargs_forwarding_calls_expr(module, *test, aliases, out);
                collect_kwargs_forwarding_calls_stmts(module, if_stmts, aliases, out);
                match elif_or_else_stmts {
                    Some(Either::Left(elif_stmt)) => {
                        collect_kwargs_forwarding_calls_stmts(module, &[*elif_stmt], aliases, out);
                    }
                    Some(Either::Right(else_stmts)) => {
                        collect_kwargs_forwarding_calls_stmts(module, else_stmts, aliases, out);
                    }
                    None => {}
                }
            }
            Stmt::For {
                iterable, stmts, ..
            } => {
                collect_kwargs_forwarding_calls_expr(module, *iterable, aliases, out);
                collect_kwargs_forwarding_calls_stmts(module, stmts, aliases, out);
            }
            _ => {}
        }
    }
}

fn collect_kwargs_forwarding_calls_expr(
    module: &crate::def::Module,
    expr: ExprId,
    aliases: &FxHashSet<Name>,
    out: &mut Vec<ForwardedKwargsCall>,
) {
    if let Expr::Call { callee, args } = &module[expr] {
        let forwards_kw = args.iter().any(|arg| {
            matches!(arg, Argument::UnpackedDict { expr } if is_kwargs_name(*expr, module, aliases))
        });
        if forwards_kw {
            let explicit_kws = args
                .iter()
                .filter_map(|arg| match arg {
                    Argument::Keyword { name, .. } if !name.is_missing() => Some(name.clone()),
                    _ => None,
                })
                .collect();
            out.push(ForwardedKwargsCall {
                callee: *callee,
                explicit_kws,
            });
        }
        collect_kwargs_forwarding_calls_expr(module, *callee, aliases, out);
        for arg in args {
            let arg_expr = match arg {
                Argument::Simple { expr }
                | Argument::Keyword { expr, .. }
                | Argument::UnpackedList { expr }
                | Argument::UnpackedDict { expr } => *expr,
            };
            collect_kwargs_forwarding_calls_expr(module, arg_expr, aliases, out);
        }
    } else if !matches!(&module[expr], Expr::Lambda { .. }) {
        module[expr].walk_child_exprs(|child| {
            collect_kwargs_forwarding_calls_expr(module, child, aliases, out);
        });
    }
}

pub(super) fn collect_kwargs_body_keys(
    db: &dyn crate::Db,
    module: &crate::def::Module,
    stmts: &[StmtId],
    kw_name: &Name,
) -> KwargsBodyKeys {
    let aliases = collect_kwargs_aliases(module, stmts, kw_name);
    let mut keys = KwargsBodyKeys {
        accessed_keys: FxHashSet::default(),
        mutated_keys: FxHashSet::default(),
    };
    collect_kwargs_body_keys_stmts(db, module, stmts, &aliases, &mut keys);
    keys
}

fn collect_kwargs_body_keys_stmts(
    db: &dyn crate::Db,
    module: &crate::def::Module,
    stmts: &[StmtId],
    aliases: &FxHashSet<Name>,
    out: &mut KwargsBodyKeys,
) {
    for stmt_id in stmts {
        match &module[*stmt_id] {
            Stmt::Assign { lhs, rhs, .. } => {
                if let Expr::Index { lhs: recv, index } = &module[*lhs]
                    && is_kwargs_name(*recv, module, aliases)
                    && let Some(key) = literal_string_from_expr(db, module, *index)
                {
                    let name = Name::from_str(key);
                    out.accessed_keys.insert(name.clone());
                    out.mutated_keys.insert(name);
                } else {
                    collect_kwargs_body_keys_expr(db, module, *lhs, aliases, out);
                }
                collect_kwargs_body_keys_expr(db, module, *rhs, aliases, out);
            }
            Stmt::Expr { expr } | Stmt::Return { expr: Some(expr) } => {
                collect_kwargs_body_keys_expr(db, module, *expr, aliases, out);
            }
            Stmt::If {
                test,
                if_stmts,
                elif_or_else_stmts,
            } => {
                collect_kwargs_body_keys_expr(db, module, *test, aliases, out);
                collect_kwargs_body_keys_stmts(db, module, if_stmts, aliases, out);
                match elif_or_else_stmts {
                    Some(Either::Left(elif_stmt)) => {
                        collect_kwargs_body_keys_stmts(db, module, &[*elif_stmt], aliases, out);
                    }
                    Some(Either::Right(else_stmts)) => {
                        collect_kwargs_body_keys_stmts(db, module, else_stmts, aliases, out);
                    }
                    None => {}
                }
            }
            Stmt::For {
                iterable, stmts, ..
            } => {
                collect_kwargs_body_keys_expr(db, module, *iterable, aliases, out);
                collect_kwargs_body_keys_stmts(db, module, stmts, aliases, out);
            }
            _ => {}
        }
    }
}

fn collect_kwargs_body_keys_expr(
    db: &dyn crate::Db,
    module: &crate::def::Module,
    expr: ExprId,
    aliases: &FxHashSet<Name>,
    out: &mut KwargsBodyKeys,
) {
    match &module[expr] {
        Expr::Index { lhs, index } if is_kwargs_name(*lhs, module, aliases) => {
            if let Some(key) = literal_string_from_expr(db, module, *index) {
                out.accessed_keys.insert(Name::from_str(key));
            }
        }
        Expr::Binary {
            lhs,
            rhs,
            op: Some(BinaryOp::MemberOp(_)),
        } if is_kwargs_name(*rhs, module, aliases) => {
            if let Some(key) = literal_string_from_expr(db, module, *lhs) {
                out.accessed_keys.insert(Name::from_str(key));
            }
        }
        Expr::Call { callee, args } => {
            if let Expr::Dot {
                expr: receiver,
                field,
            } = &module[*callee]
                && is_kwargs_name(*receiver, module, aliases)
            {
                match field.as_str() {
                    "get" => {
                        if let Some(Argument::Simple { expr: key_expr }) = args.first()
                            && let Some(key) = literal_string_from_expr(db, module, *key_expr)
                        {
                            out.accessed_keys.insert(Name::from_str(key));
                        }
                    }
                    "pop" | "setdefault" => {
                        if let Some(Argument::Simple { expr: key_expr }) = args.first()
                            && let Some(key) = literal_string_from_expr(db, module, *key_expr)
                        {
                            let name = Name::from_str(key);
                            out.accessed_keys.insert(name.clone());
                            out.mutated_keys.insert(name);
                        }
                    }
                    "update" => {
                        for arg in args {
                            if let Argument::Keyword { name, .. } = arg
                                && !name.is_missing()
                            {
                                out.mutated_keys.insert(name.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            collect_kwargs_body_keys_expr(db, module, *callee, aliases, out);
            for arg in args {
                let arg_expr = match arg {
                    Argument::Simple { expr }
                    | Argument::Keyword { expr, .. }
                    | Argument::UnpackedList { expr }
                    | Argument::UnpackedDict { expr } => *expr,
                };
                collect_kwargs_body_keys_expr(db, module, arg_expr, aliases, out);
            }
        }
        Expr::Lambda { .. } => {}
        other => {
            other.walk_child_exprs(|child| {
                collect_kwargs_body_keys_expr(db, module, child, aliases, out);
            });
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
