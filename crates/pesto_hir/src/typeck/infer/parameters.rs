//! Parameter evidence from declarations, usage, callers and rule bindings. Active
//! parameters break recursive evidence chains.

use std::sync::Arc;

use either::Either;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::Severity;
use pesto_syntax::ast::ArithAssignOp;
use pesto_syntax::ast::ArithOp;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::BitwiseOp;
use pesto_syntax::ast::LogicOp;
use rustc_hash::FxHashSet;

use super::kwargs::collect_kwargs_body_keys;
use super::kwargs::collect_kwargs_forwarding_calls;
use crate::ConstraintSource;
use crate::Name;
use crate::ParamEvidence;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Param;
use crate::def::ParamId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::resolver::Resolver;
use crate::def::scope::FunctionDef;
use crate::def::scope::ParameterDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::module;
use crate::source_map;
use crate::typeck::FileParamId;
use crate::typeck::Protocol;
use crate::typeck::RuleKind;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyData;
use crate::typeck::TyKind;
use crate::typeck::TypeRef;
use crate::typeck::builtins::builtin_types;
use crate::typeck::resolve_builtin_type_ref;
use crate::typeck::resolve_builtin_type_ref_opt;
use crate::typeck::resolve_type_ref;

impl TyContext<'_> {
    pub(crate) fn infer_param(&mut self, file: File, param: ParamId) -> Ty {
        let key = FileParamId::new(file, param);
        if let Some(ty) = self.cx.memo.type_of_param.get(&key) {
            return ty.clone();
        }
        if self.cx.active_params.contains(&key) {
            return self.unknown_ty();
        }
        let nested = !self.cx.active_params.is_empty();
        let mut evidence = ParamEvidence::default();
        let finish = |tcx: &mut Self, ty: Ty, evidence: ParamEvidence| {
            if !nested {
                tcx.cx.memo.type_of_param.insert(key, ty.clone());
                tcx.cx.memo.param_evidence.insert(key, evidence);
            }
            ty
        };

        let ty = {
            let module = module(self.db, file);
            let usage = module.param_to_def_stmt.get(&param).map(|(stmt, _)| *stmt);
            let param_idx = module.param_to_def_stmt.get(&param).map(|(_, idx)| *idx);
            let has_explicit_type_ref = module[param].type_ref().is_some();

            if !has_explicit_type_ref
                && self.shared_state.options.infer_ctx_attributes
                && let Some(ty) = self.infer_param_from_rule_usage(file, param)
            {
                evidence.record(ConstraintSource::Rule, &ty);
                return finish(self, ty, evidence);
            }

            let silent_doc_ty = |tcx: &mut Self, doc_type_ref: &Option<TypeRef>| -> Option<Ty> {
                let type_ref = doc_type_ref.as_ref()?;
                let (ty, errors) = resolve_type_ref(
                    tcx,
                    type_ref,
                    usage.map(|stmt| InFile { file, value: stmt }),
                );
                if errors.is_empty() && !ty.is_unknown() && !ty.is_any() {
                    Some(ty)
                } else {
                    None
                }
            };
            match &module[param] {
                Param::Simple {
                    name,
                    default,
                    type_ref,
                    doc_type_ref,
                    ..
                } => {
                    if let Some(type_ref) = type_ref.as_ref() {
                        let ty = self.lower_param_type_ref(file, param, type_ref, usage);
                        evidence.record(ConstraintSource::Annotation, &ty);
                        return finish(self, ty, evidence);
                    }

                    let param_name = name.clone();
                    let default_expr = *default;
                    let doc_type_ref = doc_type_ref.clone();
                    let def_stmt = usage;

                    self.cx.active_params.insert(key);
                    let stardoc_ty = silent_doc_ty(self, &doc_type_ref);
                    let stardoc_needs_refinement = stardoc_ty
                        .as_ref()
                        .is_some_and(|t| needs_outer_fallback(self.db, t));
                    let mut default_ty = None;
                    let mut has_none_default = false;
                    if let Some(expr) = default_expr
                        && !self.expr_references_active_param(file, module, expr)
                    {
                        let ty = self.infer_expr(file, expr);
                        if matches!(ty.kind(), TyKind::None) {
                            has_none_default = true;
                        } else if !ty.is_unknown()
                            && !ty.is_any()
                            && !matches!(ty.kind(), TyKind::Never)
                        {
                            default_ty = Some(ty.widen());
                        }
                    }

                    let mut body_tys = Vec::new();
                    if (stardoc_ty.is_none() || stardoc_needs_refinement)
                        && !param_name.is_missing()
                    {
                        if let Some(stmt_id) = def_stmt {
                            if let Stmt::Def { func, stmts } = &module[stmt_id] {
                                let other_param_names: FxHashSet<Name> = func
                                    .params(self.db)
                                    .iter()
                                    .map(|pid| module[*pid].name().clone())
                                    .collect();
                                let mut visited_names = FxHashSet::default();
                                let mut queue = vec![(param_name.clone(), 0usize)];
                                visited_names.insert(param_name.clone());
                                while let Some((cur_name, depth)) = queue.pop() {
                                    self.collect_param_usage_tys(
                                        file,
                                        module,
                                        &cur_name,
                                        has_none_default && cur_name == param_name,
                                        stmts,
                                        &mut body_tys,
                                    );
                                    if depth < 3 {
                                        let mut aliases = Vec::new();
                                        collect_local_aliases(
                                            module,
                                            stmts,
                                            &cur_name,
                                            &other_param_names,
                                            &mut aliases,
                                        );
                                        for alias in aliases {
                                            if visited_names.insert(alias.clone()) {
                                                queue.push((alias, depth + 1));
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(lambda_id) = module.param_to_lambda_expr.get(&param)
                            && let Expr::Lambda { body, .. } = &module[*lambda_id]
                        {
                            self.collect_param_usage_tys_expr(
                                file,
                                module,
                                &param_name,
                                *body,
                                &mut body_tys,
                            );
                        }
                    }

                    if !nested {
                        if let Some(ty) = &stardoc_ty {
                            evidence.record(ConstraintSource::Docstring, ty);
                        }
                        if let Some(ty) = &default_ty {
                            evidence.record(ConstraintSource::Default, ty);
                        } else if has_none_default {
                            evidence.record(ConstraintSource::Default, &self.none_ty());
                        }
                        evidence.sample(ConstraintSource::Body, &body_tys);
                    }

                    let inner_ty = merge_inferred_param_ty(
                        self.db,
                        stardoc_ty.clone(),
                        default_ty,
                        has_none_default,
                        body_tys,
                    );

                    let final_ty = if (stardoc_ty.is_none() || stardoc_needs_refinement)
                        && !param_name.is_missing()
                        && needs_outer_fallback(self.db, &inner_ty)
                    {
                        if let (Some(stmt_id), Some(p_idx)) = (def_stmt, param_idx) {
                            let (outer_tys, caller_passed_none) = self.collect_caller_arg_tys(
                                file,
                                module,
                                stmt_id,
                                p_idx,
                                &param_name,
                            );
                            if !nested {
                                evidence.sample(ConstraintSource::Caller, &outer_tys);
                                if caller_passed_none {
                                    evidence.record(ConstraintSource::Caller, &self.none_ty());
                                }
                            }
                            refine_inner_with_outer(
                                self.db,
                                inner_ty,
                                outer_tys,
                                has_none_default || caller_passed_none,
                            )
                        } else {
                            inner_ty
                        }
                    } else {
                        inner_ty
                    };

                    self.cx.active_params.remove(&key);
                    final_ty
                }
                Param::ArgsList {
                    type_ref,
                    doc_type_ref,
                    ..
                } => {
                    let inner = type_ref
                        .as_ref()
                        .map(|type_ref| self.lower_param_type_ref(file, param, type_ref, usage))
                        .or_else(|| silent_doc_ty(self, doc_type_ref))
                        .unwrap_or_else(|| self.unknown_ty());
                    if type_ref.is_some() {
                        evidence.record(ConstraintSource::Annotation, &inner);
                    } else if !inner.is_unknown() {
                        evidence.record(ConstraintSource::Docstring, &inner);
                    }
                    TyKind::Tuple(Tuple::Variable(inner)).intern()
                }
                Param::KwargsDict {
                    name,
                    type_ref,
                    doc_type_ref,
                    ..
                } => {
                    if let Some(type_ref) = type_ref.as_ref() {
                        let inner = self.lower_param_type_ref(file, param, type_ref, usage);
                        let ty = Ty::dict(self.string_ty(), inner, None);
                        evidence.record(ConstraintSource::Annotation, &ty);
                        return finish(self, ty, evidence);
                    }

                    let kw_name = name.clone();
                    let doc_type_ref = doc_type_ref.clone();
                    let def_stmt = usage;

                    if let Some(doc_ty) = silent_doc_ty(self, &doc_type_ref) {
                        let inner = match doc_ty.kind() {
                            TyKind::Dict(_, val_ty, _) if is_concrete_ty(val_ty) => {
                                val_ty.clone().widen()
                            }
                            _ => doc_ty.widen(),
                        };
                        let ty = Ty::dict(self.string_ty(), inner, None);
                        evidence.record(ConstraintSource::Docstring, &ty);
                        return finish(self, ty, evidence);
                    }

                    if let Some(stmt_id) = def_stmt
                        && !kw_name.is_missing()
                    {
                        self.cx.active_params.insert(key);
                        let result = self.infer_kwargs_dict_param(file, module, stmt_id, &kw_name);
                        self.cx.active_params.remove(&key);
                        result
                    } else {
                        Ty::dict(self.string_ty(), self.unknown_ty(), None)
                    }
                }
            }
        };

        finish(self, ty, evidence)
    }

    pub(super) fn expr_references_active_param(
        &self,
        file: File,
        module: &crate::def::Module,
        expr: ExprId,
    ) -> bool {
        if self.cx.active_params.is_empty() {
            return false;
        }
        let mut found = false;
        match &module[expr] {
            Expr::Name { name } => {
                let resolver =
                    Resolver::new_for_hir_execution_scope(self.db, file, ScopeHirId::Expr(expr));
                let expr_scope = resolver.scope_for_hir_id(ScopeHirId::Expr(expr));
                if let Some((_, defs)) = resolver.resolve_name(name) {
                    for def in defs {
                        if expr_scope.is_some_and(|s| def.scope > s) {
                            continue;
                        }
                        if let ScopeDef::Parameter(ParameterDef { func, index }) = &def.def {
                            let param_id = func.params(self.db)[*index];
                            let param_file = func.file(self.db);
                            if self
                                .cx
                                .active_params
                                .contains(&FileParamId::new(param_file, param_id))
                            {
                                return true;
                            }
                        }
                        break;
                    }
                }
            }
            other => {
                other.walk_child_exprs(|child| {
                    if !found && self.expr_references_active_param(file, module, child) {
                        found = true;
                    }
                });
            }
        }
        found
    }

    pub(super) fn collect_param_usage_tys(
        &mut self,
        file: File,
        module: &crate::def::Module,
        param_name: &Name,
        has_none_default: bool,
        stmts: &[StmtId],
        out: &mut Vec<Ty>,
    ) {
        for stmt_id in stmts {
            match &module[*stmt_id] {
                Stmt::Assign { lhs, rhs, op, .. } => {
                    if let Expr::Name { name } = &module[*lhs]
                        && name == param_name
                    {
                        match op {
                            Some(AssignOp::Arith(ArithAssignOp::Add)) => {
                                if !self.expr_references_active_param(file, module, *rhs) {
                                    let rhs_ty = self.infer_expr(file, *rhs);
                                    if let Some(ty) = infer_param_from_add_operand(rhs_ty.kind()) {
                                        out.push(ty);
                                    }
                                }
                            }
                            Some(AssignOp::Normal)
                                if has_none_default
                                    && !self.expr_references_active_param(file, module, *rhs) =>
                            {
                                let rhs_ty = self.infer_expr(file, *rhs);
                                if !matches!(rhs_ty.kind(), TyKind::None)
                                    && !rhs_ty.is_unknown()
                                    && !rhs_ty.is_any()
                                    && !matches!(rhs_ty.kind(), TyKind::Never)
                                {
                                    out.push(rhs_ty.widen());
                                }
                            }
                            _ => {}
                        }
                    } else if matches!(op, Some(AssignOp::Arith(ArithAssignOp::Add)))
                        && is_name_expr(module, *rhs, param_name)
                        && !self.expr_references_active_param(file, module, *lhs)
                    {
                        let lhs_ty = self.infer_expr(file, *lhs);
                        if let Some(ty) = infer_param_from_add_operand(lhs_ty.kind()) {
                            out.push(ty);
                        }
                    }
                    self.collect_param_usage_tys_expr(file, module, param_name, *rhs, out);
                }
                Stmt::Expr { expr } => {
                    self.collect_param_usage_tys_expr(file, module, param_name, *expr, out);
                }
                Stmt::Return { expr: Some(expr) } => {
                    self.collect_param_usage_tys_expr(file, module, param_name, *expr, out);
                }
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    self.collect_param_usage_tys_expr(file, module, param_name, *test, out);
                    self.collect_param_usage_tys(
                        file,
                        module,
                        param_name,
                        has_none_default,
                        if_stmts,
                        out,
                    );
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_param_usage_tys(
                                file,
                                module,
                                param_name,
                                has_none_default,
                                &[*elif_stmt],
                                out,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_param_usage_tys(
                                file,
                                module,
                                param_name,
                                has_none_default,
                                else_stmts,
                                out,
                            );
                        }
                        None => {}
                    }
                }
                Stmt::For {
                    iterable,
                    targets,
                    stmts,
                } => {
                    if matches!(&module[*iterable], Expr::Name { name } if name == param_name) {
                        out.push(TyKind::Protocol(Protocol::Iterable(self.unknown_ty())).intern());
                    } else {
                        self.collect_param_usage_tys_expr(file, module, param_name, *iterable, out);
                    }
                    if !targets
                        .iter()
                        .any(|t| expr_binds_name(module, *t, param_name))
                    {
                        self.collect_param_usage_tys(
                            file,
                            module,
                            param_name,
                            has_none_default,
                            stmts,
                            out,
                        );
                    }
                }
                // Do not descend into nested `def` bodies.
                _ => {}
            }
        }
    }

    fn collect_param_usage_tys_expr(
        &mut self,
        file: File,
        module: &crate::def::Module,
        param_name: &Name,
        expr: ExprId,
        out: &mut Vec<Ty>,
    ) {
        match &module[expr] {
            Expr::Call { callee, args } => {
                // Method calls directly on the parameter, e.g. `param.startswith(...)`, `param.append(...)`.
                if let Expr::Dot {
                    expr: receiver,
                    field,
                } = &module[*callee]
                    && matches!(&module[*receiver], Expr::Name { name } if name == param_name)
                    && let Some(ty) =
                        self.infer_param_from_method_call(file, module, field.as_str(), args)
                {
                    out.push(ty);
                }

                // Argument forwarding to typed callables (walking down compound expressions).
                let mut pos_idx = 0usize;
                let mut forwarded: Vec<(ParamArgKey<'_>, ExprId)> = Vec::new();
                let mut can_forward = true;
                for arg in args {
                    match arg {
                        Argument::Simple { expr: arg_expr } => {
                            if can_forward
                                && expr_contains_param_name(module, *arg_expr, param_name)
                            {
                                forwarded.push((ParamArgKey::Positional(pos_idx), *arg_expr));
                            }
                            pos_idx += 1;
                        }
                        Argument::Keyword {
                            name: kw_name,
                            expr: arg_expr,
                        } => {
                            can_forward = false;
                            if expr_contains_param_name(module, *arg_expr, param_name) {
                                forwarded.push((ParamArgKey::Keyword(kw_name), *arg_expr));
                            }
                        }
                        Argument::UnpackedList { .. } | Argument::UnpackedDict { .. } => {
                            can_forward = false;
                        }
                    }
                }

                if !forwarded.is_empty()
                    && !self.expr_references_active_param(file, module, *callee)
                {
                    let callee_ty = self.infer_expr(file, *callee);
                    for (arg_key, arg_expr) in forwarded {
                        let mut visited = FxHashSet::default();
                        if let Some(expected_ty) =
                            self.expected_param_ty_for_call(&callee_ty, arg_key, 0, &mut visited)
                        {
                            propagate_expected_ty_to_param(
                                module,
                                arg_expr,
                                param_name,
                                &expected_ty,
                                out,
                            );
                        }
                    }
                }

                self.collect_param_usage_tys_expr(file, module, param_name, *callee, out);
                for arg in args {
                    let arg_expr = match arg {
                        Argument::Simple { expr }
                        | Argument::Keyword { expr, .. }
                        | Argument::UnpackedList { expr }
                        | Argument::UnpackedDict { expr } => *expr,
                    };
                    self.collect_param_usage_tys_expr(file, module, param_name, arg_expr, out);
                }
            }
            Expr::Dot {
                expr: receiver,
                field,
            } => {
                if self.shared_state.options.infer_ctx_attributes
                    && is_name_expr(module, *receiver, param_name)
                {
                    let ctx_name = match field.as_str() {
                        "actions" | "runfiles" | "bin_dir" | "genfiles_dir" | "build_file_path"
                        | "expand_location" | "resolve_command" | "resolve_tools"
                        | "split_attr" => Some("ctx"),
                        "download_and_extract"
                        | "report_progress"
                        | "which"
                        | "watch"
                        | "watch_tree"
                        | "getenv" => Some("repository_ctx"),
                        "modules"
                        | "extension_metadata"
                        | "root_module_has_non_dev_dependency"
                        | "is_dev_dependency"
                        | "is_isolated" => Some("module_ctx"),
                        _ => None,
                    };
                    if let Some(ctx_name) = ctx_name
                        && let Some(ty) =
                            builtin_types(self.db).types(self.db).get(ctx_name).cloned()
                    {
                        out.push(ty);
                    }
                }
                self.collect_param_usage_tys_expr(file, module, param_name, *receiver, out);
            }
            Expr::Binary { lhs, rhs, op } => {
                if let Some(op) = op {
                    let lhs_is_param = is_name_expr(module, *lhs, param_name);
                    let rhs_is_param = is_name_expr(module, *rhs, param_name);
                    if lhs_is_param && !self.expr_references_active_param(file, module, *rhs) {
                        let rhs_ty = self.infer_expr(file, *rhs);
                        if let Some(ty) =
                            infer_param_from_binary_op(op.clone(), true, rhs_ty.kind(), self.db)
                        {
                            out.push(ty);
                        }
                    } else if rhs_is_param && !self.expr_references_active_param(file, module, *lhs)
                    {
                        let lhs_ty = self.infer_expr(file, *lhs);
                        if let Some(ty) =
                            infer_param_from_binary_op(op.clone(), false, lhs_ty.kind(), self.db)
                        {
                            out.push(ty);
                        }
                    }
                }
                self.collect_param_usage_tys_expr(file, module, param_name, *lhs, out);
                self.collect_param_usage_tys_expr(file, module, param_name, *rhs, out);
            }
            Expr::ListComp {
                expr: body,
                comp_clauses,
            } => {
                let mut shadowed = false;
                for clause in comp_clauses {
                    match clause {
                        crate::def::CompClause::For { iterable, targets } => {
                            if !shadowed && is_name_expr(module, *iterable, param_name) {
                                out.push(
                                    TyKind::Protocol(Protocol::Iterable(self.unknown_ty()))
                                        .intern(),
                                );
                            } else if !shadowed {
                                self.collect_param_usage_tys_expr(
                                    file, module, param_name, *iterable, out,
                                );
                            }
                            if targets
                                .iter()
                                .any(|t| expr_binds_name(module, *t, param_name))
                            {
                                shadowed = true;
                            }
                        }
                        crate::def::CompClause::If { test } => {
                            if !shadowed {
                                self.collect_param_usage_tys_expr(
                                    file, module, param_name, *test, out,
                                );
                            }
                        }
                    }
                }
                if !shadowed {
                    self.collect_param_usage_tys_expr(file, module, param_name, *body, out);
                }
            }
            Expr::DictComp {
                entry,
                comp_clauses,
            } => {
                let mut shadowed = false;
                for clause in comp_clauses {
                    match clause {
                        crate::def::CompClause::For { iterable, targets } => {
                            if !shadowed && is_name_expr(module, *iterable, param_name) {
                                out.push(
                                    TyKind::Protocol(Protocol::Iterable(self.unknown_ty()))
                                        .intern(),
                                );
                            } else if !shadowed {
                                self.collect_param_usage_tys_expr(
                                    file, module, param_name, *iterable, out,
                                );
                            }
                            if targets
                                .iter()
                                .any(|t| expr_binds_name(module, *t, param_name))
                            {
                                shadowed = true;
                            }
                        }
                        crate::def::CompClause::If { test } => {
                            if !shadowed {
                                self.collect_param_usage_tys_expr(
                                    file, module, param_name, *test, out,
                                );
                            }
                        }
                    }
                }
                if !shadowed {
                    self.collect_param_usage_tys_expr(file, module, param_name, entry.key, out);
                    self.collect_param_usage_tys_expr(file, module, param_name, entry.value, out);
                }
            }
            // Do not descend into lambdas.
            Expr::Lambda { .. } => {}
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.collect_param_usage_tys_expr(file, module, param_name, child, out);
                }
            }
        }
    }

    pub(super) fn infer_param_from_method_call(
        &mut self,
        file: File,
        module: &crate::def::Module,
        method: &str,
        args: &[Argument],
    ) -> Option<Ty> {
        match method {
            "startswith" | "endswith" | "split" | "rsplit" | "splitlines" | "strip" | "lstrip"
            | "rstrip" | "replace" | "lower" | "upper" | "title" | "capitalize" | "find"
            | "rfind" | "partition" | "rpartition" | "join" | "format" | "elems"
            | "removeprefix" | "removesuffix" | "isdigit" | "isalpha" | "isalnum" | "isspace"
            | "isupper" | "islower" => Some(self.string_ty()),
            "append" => {
                let elem_ty = args
                    .first()
                    .and_then(|arg| match arg {
                        Argument::Simple { expr }
                            if !self.expr_references_active_param(file, module, *expr) =>
                        {
                            Some(self.infer_expr(file, *expr).widen())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| self.unknown_ty());
                Some(Ty::list(elem_ty))
            }
            "insert" => {
                let elem_ty = args
                    .get(1)
                    .and_then(|arg| match arg {
                        Argument::Simple { expr }
                            if !self.expr_references_active_param(file, module, *expr) =>
                        {
                            Some(self.infer_expr(file, *expr).widen())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| self.unknown_ty());
                Some(Ty::list(elem_ty))
            }
            "extend" => Some(Ty::list(self.unknown_ty())),
            "keys" | "values" | "items" | "setdefault" | "update" | "popitem" => {
                Some(Ty::dict(self.unknown_ty(), self.unknown_ty(), None))
            }
            "get" => {
                let key_ty = args
                    .first()
                    .and_then(|arg| match arg {
                        Argument::Simple { expr }
                            if !self.expr_references_active_param(file, module, *expr) =>
                        {
                            let ty = self.infer_expr(file, *expr).widen();
                            if !ty.is_unknown() && !ty.is_any() {
                                Some(ty)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| self.unknown_ty());
                Some(Ty::dict(key_ty, self.unknown_ty(), None))
            }
            "to_list" => Some(Ty::depset(self.unknown_ty())),
            _ => None,
        }
    }

    pub(super) fn expected_param_ty_for_call(
        &mut self,
        callee_ty: &Ty,
        arg_key: ParamArgKey<'_>,
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
    ) -> Option<Ty> {
        let db = self.db;
        match callee_ty.kind() {
            TyKind::Rule(rule) => match arg_key {
                ParamArgKey::Keyword(kw) => rule
                    .attrs(db)
                    .find(|(name, _)| *name == kw)
                    .map(|(_, attr)| attr.expected_ty(self.db)),
                ParamArgKey::Positional(_) => None,
            },
            TyKind::Macro(makro) => match arg_key {
                ParamArgKey::Keyword(kw) => makro
                    .attrs()
                    .find(|(name, _)| *name == kw)
                    .map(|(_, attr)| attr.expected_ty(self.db)),
                ParamArgKey::Positional(_) => None,
            },
            TyKind::Tag(tag_class) => match arg_key {
                ParamArgKey::Keyword(kw) => tag_class
                    .attrs
                    .iter()
                    .flat_map(|attrs| attrs.iter())
                    .find(|data| &data.name == kw)
                    .map(|data| data.attr.expected_ty(db)),
                ParamArgKey::Positional(_) => None,
            },
            TyKind::BuiltinFunction(func) => {
                let params = func.params(db);
                let matched = match arg_key {
                    ParamArgKey::Keyword(kw) => params.iter().find(|p| p.name() == *kw),
                    ParamArgKey::Positional(idx) => params.get(idx),
                }?;
                Some(resolve_builtin_type_ref_opt(db, matched.type_ref()))
            }
            TyKind::IntrinsicFunction(func, subst) => {
                let params = func.params(db);
                let matched = match arg_key {
                    ParamArgKey::Keyword(kw) => params.iter().find(|p| p.name() == Some(kw)),
                    ParamArgKey::Positional(idx) => params.get(idx),
                }?;
                matched.ty().map(|ty| ty.substitute(&subst.args))
            }
            TyKind::Subrule(subrule) => {
                let impl_fn = subrule.implementation.as_ref()?;
                let func = impl_fn.func();
                let file = func.file(db);
                let mod_info = module(db, file);
                let params: Vec<_> = func
                    .params(db)
                    .iter()
                    .copied()
                    .skip(1)
                    .filter(|p| !subrule.has_attr(mod_info[*p].name()))
                    .collect();
                let matched = match arg_key {
                    ParamArgKey::Keyword(kw) => {
                        params.into_iter().find(|p| mod_info[*p].name() == kw)
                    }
                    ParamArgKey::Positional(idx) => params.get(idx).copied(),
                }?;
                Some(self.infer_param(file, matched))
            }
            TyKind::Function(callee_def) => {
                let func = callee_def.func();
                let callee_file = func.file(db);
                let callee_mod = module(db, callee_file);
                let params = func.params(db);
                let direct_param = match arg_key {
                    ParamArgKey::Keyword(kw) => params.iter().copied().find(
                        |p| matches!(&callee_mod[*p], Param::Simple { name, .. } if name == kw),
                    ),
                    ParamArgKey::Positional(idx) => params
                        .get(idx)
                        .copied()
                        .filter(|p| matches!(&callee_mod[*p], Param::Simple { .. })),
                };
                if let Some(param_id) = direct_param {
                    let ty = self.infer_param(callee_file, param_id);
                    if !ty.is_unknown() && !ty.is_any() {
                        return Some(ty);
                    }
                }

                // Follow **kwargs forwarding into inner rule/macro/function calls.
                if depth >= 4 {
                    return None;
                }
                let ParamArgKey::Keyword(kw) = arg_key else {
                    return None;
                };
                let stmt = callee_def.stmt()?;
                if !visited_stmts.insert(stmt) {
                    return None;
                }
                let kw_name = params.iter().find_map(|p| match &callee_mod[*p] {
                    Param::KwargsDict { name, .. } if !name.is_missing() => Some(name.clone()),
                    _ => None,
                })?;
                if let Stmt::Def { stmts, .. } = &callee_mod[stmt.value] {
                    let body_keys = collect_kwargs_body_keys(self.db, callee_mod, stmts, &kw_name);
                    let mut inner_calls = Vec::new();
                    collect_kwargs_forwarding_calls(callee_mod, stmts, &kw_name, &mut inner_calls);
                    for call in inner_calls {
                        if call.explicit_kws.contains(kw) && !body_keys.accessed_keys.contains(kw) {
                            continue;
                        }
                        let inner_ty = self.infer_expr(callee_file, call.callee);
                        if let Some(ty) = self.expected_param_ty_for_call(
                            &inner_ty,
                            arg_key,
                            depth + 1,
                            visited_stmts,
                        ) && !ty.is_unknown()
                            && !ty.is_any()
                        {
                            return Some(ty);
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn collect_caller_arg_tys(
        &mut self,
        file: File,
        module: &crate::def::Module,
        def_stmt_id: StmtId,
        param_idx: usize,
        param_name: &Name,
    ) -> (Vec<Ty>, bool) {
        let Stmt::Def { func, .. } = &module[def_stmt_id] else {
            return (Vec::new(), false);
        };
        let func_name = func.name(self.db);
        if func_name.is_missing() {
            return (Vec::new(), false);
        }
        let params = func.params(self.db);
        let is_keyword_only = params
            .iter()
            .take(param_idx)
            .any(|pid| !matches!(module[*pid], Param::Simple { .. }));

        let mut arg_exprs = Vec::new();
        self.collect_caller_arg_exprs_stmts(
            file,
            module,
            &module.top_level,
            def_stmt_id,
            &func_name,
            param_idx,
            param_name,
            is_keyword_only,
            &mut arg_exprs,
        );

        let mut outer_tys = Vec::new();
        let mut saw_none = false;
        for arg_expr in arg_exprs {
            if self.expr_references_active_param(file, module, arg_expr) {
                continue;
            }
            let arg_ty = self.infer_expr(file, arg_expr);
            if matches!(arg_ty.kind(), TyKind::None) {
                saw_none = true;
            } else if !arg_ty.is_unknown()
                && !arg_ty.is_any()
                && !matches!(arg_ty.kind(), TyKind::Never)
            {
                outer_tys.push(arg_ty.widen());
            }
        }
        (outer_tys, saw_none)
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_caller_arg_exprs_stmts(
        &self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
        target_stmt_id: StmtId,
        target_name: &Name,
        param_idx: usize,
        param_name: &Name,
        is_keyword_only: bool,
        out: &mut Vec<ExprId>,
    ) {
        for stmt_id in stmts {
            if *stmt_id == target_stmt_id {
                continue;
            }
            match &module[*stmt_id] {
                Stmt::Def { stmts, .. } => {
                    self.collect_caller_arg_exprs_stmts(
                        file,
                        module,
                        stmts,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                }
                Stmt::If {
                    test,
                    if_stmts,
                    elif_or_else_stmts,
                } => {
                    self.collect_caller_arg_exprs_expr(
                        file,
                        module,
                        *test,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                    self.collect_caller_arg_exprs_stmts(
                        file,
                        module,
                        if_stmts,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.collect_caller_arg_exprs_stmts(
                                file,
                                module,
                                &[*elif_stmt],
                                target_stmt_id,
                                target_name,
                                param_idx,
                                param_name,
                                is_keyword_only,
                                out,
                            );
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.collect_caller_arg_exprs_stmts(
                                file,
                                module,
                                else_stmts,
                                target_stmt_id,
                                target_name,
                                param_idx,
                                param_name,
                                is_keyword_only,
                                out,
                            );
                        }
                        None => {}
                    }
                }
                Stmt::For {
                    iterable, stmts, ..
                } => {
                    self.collect_caller_arg_exprs_expr(
                        file,
                        module,
                        *iterable,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                    self.collect_caller_arg_exprs_stmts(
                        file,
                        module,
                        stmts,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                }
                Stmt::Assign { rhs, .. } => {
                    self.collect_caller_arg_exprs_expr(
                        file,
                        module,
                        *rhs,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                }
                Stmt::Expr { expr } | Stmt::Return { expr: Some(expr) } => {
                    self.collect_caller_arg_exprs_expr(
                        file,
                        module,
                        *expr,
                        target_stmt_id,
                        target_name,
                        param_idx,
                        param_name,
                        is_keyword_only,
                        out,
                    );
                }
                _ => {}
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_caller_arg_exprs_expr(
        &self,
        file: File,
        module: &crate::def::Module,
        expr: ExprId,
        target_stmt_id: StmtId,
        target_name: &Name,
        param_idx: usize,
        param_name: &Name,
        is_keyword_only: bool,
        out: &mut Vec<ExprId>,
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
                let mut pos_idx = 0usize;
                let mut allow_positional = !is_keyword_only;
                for arg in args {
                    match arg {
                        Argument::Simple { expr } => {
                            if allow_positional && pos_idx == param_idx {
                                out.push(*expr);
                            }
                            pos_idx += 1;
                        }
                        Argument::Keyword { name: kw, expr } => {
                            allow_positional = false;
                            if kw == param_name {
                                out.push(*expr);
                            }
                        }
                        Argument::UnpackedList { .. } | Argument::UnpackedDict { .. } => {
                            allow_positional = false;
                        }
                    }
                }
            }
        }
        module[expr].walk_child_exprs(|child| {
            self.collect_caller_arg_exprs_expr(
                file,
                module,
                child,
                target_stmt_id,
                target_name,
                param_idx,
                param_name,
                is_keyword_only,
                out,
            );
        });
    }

    fn infer_param_from_rule_usage(&mut self, file: File, param: ParamId) -> Option<Ty> {
        let module = module(self.db, file);
        let (stmt_id, param_idx) = *module.param_to_def_stmt.get(&param)?;
        let Stmt::Def { func, .. } = module[stmt_id] else {
            return None;
        };
        let (name, num_params) = (func.name(self.db), func.params(self.db).len());
        let param_name = match &module[param] {
            Param::Simple { name, .. } => Some(name.clone()),
            _ => None,
        };
        let call_expr_id = *module.call_expr_with_impl_fn.get(&name)?;
        if let Expr::Call { callee, .. } = &module[call_expr_id]
            && matches!(&module[*callee], Expr::Name { name } if name.as_str() == "transition")
        {
            return match param_idx {
                0 => Some(Ty::dict(self.string_ty(), self.any_ty(), None)),
                1 => Some(self.transition_attributes(file, call_expr_id)),
                _ => None,
            };
        }
        let callee_ty = self.infer_expr(file, call_expr_id);
        match callee_ty.kind() {
            TyKind::Rule(rule) if num_params == 1 && param_idx == 0 => {
                let ty = builtin_types(self.db).types(self.db).get(match rule.kind {
                    RuleKind::Build => "ctx",
                    RuleKind::Repository => "repository_ctx",
                })?;
                match (ty.kind(), &rule.attrs) {
                    (TyKind::BuiltinType(ty, _), Some(attrs)) => Some(
                        TyKind::BuiltinType(
                            *ty,
                            Some(TyData::Attributes(rule.kind.clone(), Arc::clone(attrs))),
                        )
                        .intern(),
                    ),
                    _ => Some(ty.clone()),
                }
            }
            TyKind::Aspect(aspect) => match param_idx {
                0 => Some(Ty::target()),
                1 => {
                    let ty = builtin_types(self.db).types(self.db).get("ctx")?;
                    match (ty.kind(), &aspect.attrs) {
                        (TyKind::BuiltinType(ty, _), Some(attrs)) => Some(
                            TyKind::BuiltinType(
                                *ty,
                                Some(TyData::Attributes(RuleKind::Build, Arc::clone(attrs))),
                            )
                            .intern(),
                        ),
                        _ => Some(ty.clone()),
                    }
                }
                _ => None,
            },
            TyKind::ModuleExtension(_) if param_idx == 0 => builtin_types(self.db)
                .types(self.db)
                .get("module_ctx")
                .cloned(),
            TyKind::Subrule(subrule) => {
                if param_idx == 0 {
                    builtin_types(self.db)
                        .types(self.db)
                        .get("subrule_ctx")
                        .cloned()
                } else {
                    let pname = param_name?;
                    subrule
                        .attr(&pname)
                        .map(|attr| attr.resolved_ty(self.db, &RuleKind::Build))
                }
            }
            TyKind::Macro(makro) => {
                let pname = param_name?;
                makro
                    .attrs()
                    .find(|(n, _)| **n == pname)
                    .map(|(_, attr)| attr.expected_ty(self.db))
            }
            TyKind::BuiltinType(ty, _) if ty.name(self.db).as_str() == "transition" => {
                match param_idx {
                    0 => Some(Ty::dict(self.string_ty(), self.any_ty(), None)),
                    1 => Some(self.transition_attributes(file, call_expr_id)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn lower_param_type_ref(
        &mut self,
        file: File,
        param: ParamId,
        type_ref: &TypeRef,
        usage: Option<StmtId>,
    ) -> Ty {
        let (ty, errors) = usage.map_or_else(
            || resolve_builtin_type_ref(self.db, type_ref),
            |usage| resolve_type_ref(self, type_ref, Some(InFile { file, value: usage })),
        );

        // TODO(withered-magic): This will eventually need to handle diagnostics
        // for other places that type comments can appear.
        for error in errors {
            if let Some(ptr) = source_map(self.db, file).param_map_back.get(&param) {
                self.add_diagnostic_for_range(
                    file,
                    Severity::Warning,
                    ptr.syntax_node_ptr().text_range(),
                    None,
                    error,
                );
            }
        }

        ty
    }
}
#[derive(Clone, Copy)]
pub(super) enum ParamArgKey<'a> {
    Positional(usize),
    Keyword(&'a Name),
}

pub(super) fn is_name_expr(module: &crate::def::Module, expr: ExprId, target: &Name) -> bool {
    matches!(&module[expr], Expr::Name { name } if name == target)
}
fn expr_contains_param_name(module: &crate::def::Module, expr: ExprId, target: &Name) -> bool {
    match &module[expr] {
        Expr::Name { name } => name == target,
        Expr::Paren { expr } => expr_contains_param_name(module, *expr, target),
        Expr::Binary {
            lhs,
            rhs,
            op: Some(BinaryOp::Arith(ArithOp::Add) | BinaryOp::Logic(LogicOp::Or)),
        } => {
            expr_contains_param_name(module, *lhs, target)
                || expr_contains_param_name(module, *rhs, target)
        }
        Expr::If {
            if_expr, else_expr, ..
        } => {
            expr_contains_param_name(module, *if_expr, target)
                || expr_contains_param_name(module, *else_expr, target)
        }
        Expr::List { exprs } => exprs
            .iter()
            .any(|e| expr_contains_param_name(module, *e, target)),
        Expr::Call { callee, args } => {
            if matches!(&module[*callee], Expr::Name { name } if name.as_str() == "list")
                && args.len() == 1
                && let Argument::Simple { expr } = &args[0]
            {
                return expr_contains_param_name(module, *expr, target);
            }
            false
        }
        _ => false,
    }
}

fn propagate_expected_ty_to_param(
    module: &crate::def::Module,
    expr: ExprId,
    target: &Name,
    expected_ty: &Ty,
    out: &mut Vec<Ty>,
) {
    if expected_ty.is_unknown() || expected_ty.is_any() {
        return;
    }
    match &module[expr] {
        Expr::Name { name } if name == target => {
            out.push(expected_ty.clone());
        }
        Expr::Paren { expr } => {
            propagate_expected_ty_to_param(module, *expr, target, expected_ty, out);
        }
        Expr::Binary {
            lhs,
            rhs,
            op: Some(BinaryOp::Arith(ArithOp::Add)),
        } => {
            let add_ty = match expected_ty.kind() {
                TyKind::String(_)
                | TyKind::List(_)
                | TyKind::Int(_)
                | TyKind::Float
                | TyKind::Bytes => Some(expected_ty.clone()),
                TyKind::Protocol(Protocol::Sequence(e) | Protocol::Iterable(e)) => {
                    Some(Ty::list(e.clone()))
                }
                _ => None,
            };
            if let Some(add_ty) = add_ty {
                propagate_expected_ty_to_param(module, *lhs, target, &add_ty, out);
                propagate_expected_ty_to_param(module, *rhs, target, &add_ty, out);
            }
        }
        Expr::Binary {
            lhs,
            rhs,
            op: Some(BinaryOp::Logic(LogicOp::Or)),
        } => {
            propagate_expected_ty_to_param(module, *lhs, target, expected_ty, out);
            propagate_expected_ty_to_param(module, *rhs, target, expected_ty, out);
        }
        Expr::If {
            if_expr, else_expr, ..
        } => {
            propagate_expected_ty_to_param(module, *if_expr, target, expected_ty, out);
            propagate_expected_ty_to_param(module, *else_expr, target, expected_ty, out);
        }
        Expr::List { exprs } => {
            let elem_ty = match expected_ty.kind() {
                TyKind::List(elem)
                | TyKind::Protocol(Protocol::Sequence(elem) | Protocol::Iterable(elem))
                    if !elem.is_unknown() && !elem.is_any() =>
                {
                    Some(elem.clone())
                }
                _ => None,
            };
            if let Some(elem_ty) = elem_ty {
                for elem_expr in exprs {
                    propagate_expected_ty_to_param(module, *elem_expr, target, &elem_ty, out);
                }
            }
        }
        Expr::Call { callee, args }
            if matches!(&module[*callee], Expr::Name { name } if name.as_str() == "list")
                && args.len() == 1
                && matches!(expected_ty.kind(), TyKind::List(_)) =>
        {
            if let Argument::Simple { expr } = &args[0] {
                propagate_expected_ty_to_param(module, *expr, target, expected_ty, out);
            }
        }
        _ => {}
    }
}

fn is_alias_rhs(module: &crate::def::Module, expr: ExprId, target: &Name) -> bool {
    match &module[expr] {
        Expr::Name { name } => name == target,
        Expr::Paren { expr } => is_alias_rhs(module, *expr, target),
        Expr::Binary {
            lhs,
            op: Some(BinaryOp::Logic(LogicOp::Or)),
            ..
        } => is_alias_rhs(module, *lhs, target),
        Expr::Call { callee, args } => {
            if matches!(&module[*callee], Expr::Name { name } if name.as_str() == "list")
                && args.len() == 1
                && let Argument::Simple { expr } = &args[0]
            {
                return is_alias_rhs(module, *expr, target);
            }
            false
        }
        _ => false,
    }
}

fn collect_local_aliases(
    module: &crate::def::Module,
    stmts: &[StmtId],
    target: &Name,
    param_names: &FxHashSet<Name>,
    out: &mut Vec<Name>,
) {
    for stmt_id in stmts {
        match &module[*stmt_id] {
            Stmt::Assign {
                lhs,
                rhs,
                op: Some(AssignOp::Normal),
                ..
            } => {
                if let Expr::Name { name: alias } = &module[*lhs]
                    && alias != target
                    && !param_names.contains(alias)
                    && is_alias_rhs(module, *rhs, target)
                {
                    out.push(alias.clone());
                }
            }
            Stmt::If {
                if_stmts,
                elif_or_else_stmts,
                ..
            } => {
                collect_local_aliases(module, if_stmts, target, param_names, out);
                match elif_or_else_stmts {
                    Some(Either::Left(elif_stmt)) => {
                        collect_local_aliases(module, &[*elif_stmt], target, param_names, out);
                    }
                    Some(Either::Right(else_stmts)) => {
                        collect_local_aliases(module, else_stmts, target, param_names, out);
                    }
                    None => {}
                }
            }
            Stmt::For { stmts, .. } => {
                collect_local_aliases(module, stmts, target, param_names, out);
            }
            _ => {}
        }
    }
}

fn expr_binds_name(module: &crate::def::Module, expr: ExprId, target: &Name) -> bool {
    match &module[expr] {
        Expr::Name { name } => name == target,
        Expr::Tuple { exprs } | Expr::List { exprs } => {
            exprs.iter().any(|e| expr_binds_name(module, *e, target))
        }
        Expr::Paren { expr } => expr_binds_name(module, *expr, target),
        _ => false,
    }
}

pub(super) fn infer_param_from_add_operand(other: &TyKind) -> Option<Ty> {
    match other {
        TyKind::String(_) => Some(Ty::string()),
        TyKind::List(t) | TyKind::Protocol(Protocol::Sequence(t) | Protocol::Iterable(t)) => {
            Some(Ty::list(t.widen()))
        }
        TyKind::Int(_) => Some(Ty::int()),
        TyKind::Float => Some(TyKind::Float.intern()),
        TyKind::Bytes => Some(TyKind::Bytes.intern()),
        _ => None,
    }
}

pub(super) fn infer_param_from_binary_op(
    op: BinaryOp,
    param_on_lhs: bool,
    other: &TyKind,
    db: &dyn crate::Db,
) -> Option<Ty> {
    match op {
        BinaryOp::Arith(ArithOp::Add) => infer_param_from_add_operand(other),
        BinaryOp::Arith(ArithOp::Sub | ArithOp::Div | ArithOp::Flr) => match other {
            TyKind::Int(_) => Some(Ty::int()),
            TyKind::Float => Some(TyKind::Float.intern()),
            _ => None,
        },
        BinaryOp::Arith(ArithOp::Mod) => {
            if param_on_lhs {
                match other {
                    TyKind::String(_) | TyKind::Tuple(_) | TyKind::Dict(_, _, _) => {
                        Some(Ty::string())
                    }
                    _ => None,
                }
            } else if let TyKind::String(Some(fmt)) = other {
                infer_param_from_percent_rhs(fmt.value(db))
            } else {
                None
            }
        }
        BinaryOp::Bitwise(BitwiseOp::Or) => match other {
            TyKind::Dict(k, v, _) => Some(Ty::dict(k.widen(), v.widen(), None)),
            TyKind::Int(_) => Some(Ty::int()),
            _ => None,
        },
        BinaryOp::Logic(LogicOp::Or) if param_on_lhs => match other {
            TyKind::None | TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never => None,
            _ => Some(other.clone().intern().widen()),
        },
        _ => None,
    }
}

fn infer_param_from_percent_rhs(fmt: &str) -> Option<Ty> {
    if fmt.contains("%(") {
        return Some(Ty::dict(Ty::string(), Ty::unknown(), None));
    }
    let bytes = fmt.as_bytes();
    let mut i = 0;
    let mut spec: Option<u8> = None;
    let mut count = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
                i += 2;
                continue;
            }
            let mut j = i + 1;
            while j < bytes.len()
                && matches!(bytes[j], b'-' | b'+' | b' ' | b'#' | b'0'..=b'9' | b'.')
            {
                j += 1;
            }
            if j < bytes.len() {
                spec = Some(bytes[j]);
                count += 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    if count != 1 {
        return None;
    }
    match spec? {
        b'd' | b'i' | b'x' | b'X' | b'o' => Some(Ty::int()),
        b'e'..=b'g' => Some(TyKind::Float.intern()),
        _ => None,
    }
}
pub(super) fn is_concrete_ty(ty: &Ty) -> bool {
    !ty.is_unknown() && !ty.is_any()
}

pub(super) fn merge_inferred_param_ty(
    db: &dyn crate::Db,
    stardoc_ty: Option<Ty>,
    default_ty: Option<Ty>,
    has_none_default: bool,
    body_tys: Vec<Ty>,
) -> Ty {
    if let Some(ty) = stardoc_ty {
        let ty = ty.widen();
        if needs_outer_fallback(db, &ty) {
            let hints: Vec<Ty> = default_ty.into_iter().chain(body_tys).collect();
            if !hints.is_empty() {
                return refine_inner_with_outer(db, ty, hints, has_none_default);
            }
        }
        return attach_none_if_needed(ty, has_none_default);
    }

    let mut candidates = Vec::new();
    for ty in default_ty.into_iter().chain(body_tys) {
        let ty = ty.widen();
        if matches!(
            ty.kind(),
            TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never | TyKind::None
        ) {
            continue;
        }
        candidates.push(ty);
    }

    if candidates.is_empty() {
        return Ty::unknown();
    }

    let has_concrete_list = candidates
        .iter()
        .any(|t| matches!(t.kind(), TyKind::List(elem) if is_concrete_ty(elem)));
    let has_concrete_depset = candidates
        .iter()
        .any(|t| matches!(t.kind(), TyKind::Depset(elem) if is_concrete_ty(elem)));
    let has_concrete_dict = candidates.iter().any(|t| {
        matches!(
            t.kind(),
            TyKind::Dict(k, v, _) if is_concrete_ty(k) || is_concrete_ty(v)
        )
    });
    let has_concrete_iterable = candidates.iter().any(|t| {
        matches!(
            t.kind(),
            TyKind::List(_)
                | TyKind::Dict(_, _, _)
                | TyKind::Tuple(_)
                | TyKind::String(_)
                | TyKind::Bytes
                | TyKind::Range
        ) || matches!(
            t.kind(),
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if is_concrete_ty(elem)
        )
    });

    let mut refined = Vec::new();
    for ty in &candidates {
        match ty.kind() {
            TyKind::List(elem) if !is_concrete_ty(elem) && has_concrete_list => {}
            TyKind::Depset(elem) if !is_concrete_ty(elem) && has_concrete_depset => {}
            TyKind::Dict(k, v, _)
                if !is_concrete_ty(k) && !is_concrete_ty(v) && has_concrete_dict => {}
            TyKind::Dict(k, v, _)
                if !is_concrete_ty(v)
                    && candidates.iter().any(|other| {
                        matches!(
                            other.kind(),
                            TyKind::Dict(ok, ov, _) if ok == k && is_concrete_ty(ov)
                        )
                    }) => {}
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if !is_concrete_ty(elem) && has_concrete_iterable => {}
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if candidates
                    .iter()
                    .any(|other| matches!(other.kind(), TyKind::List(le) if le == elem)) => {}
            _ => refined.push(ty.clone()),
        }
    }

    if refined.is_empty() {
        return Ty::unknown();
    }

    let merged = Ty::union(refined.into_iter());
    if has_none_default {
        let already_nullable = match merged.kind() {
            TyKind::None => true,
            TyKind::Union(tys) => tys.iter().any(|t| matches!(t.kind(), TyKind::None)),
            _ => false,
        };
        if already_nullable {
            merged
        } else {
            Ty::union([merged, Ty::none()].into_iter())
        }
    } else {
        merged
    }
}

pub(super) fn ty_contains_unknown_or_any(ty: &Ty) -> bool {
    match ty.kind() {
        TyKind::Unknown | TyKind::Any | TyKind::Unbound => true,
        TyKind::List(t)
        | TyKind::Depset(t)
        | TyKind::Tuple(Tuple::Variable(t))
        | TyKind::Protocol(Protocol::Iterable(t) | Protocol::Sequence(t)) => {
            ty_contains_unknown_or_any(t)
        }
        TyKind::Dict(k, v, _) => ty_contains_unknown_or_any(k) || ty_contains_unknown_or_any(v),
        TyKind::Tuple(Tuple::Simple(ts)) | TyKind::Union(ts) => {
            ts.iter().any(ty_contains_unknown_or_any)
        }
        _ => false,
    }
}

pub(super) fn ty_contains_unknown_any_or_union(ty: &Ty) -> bool {
    match ty.kind() {
        TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Union(_) => true,
        TyKind::List(t)
        | TyKind::Depset(t)
        | TyKind::Tuple(Tuple::Variable(t))
        | TyKind::Protocol(Protocol::Iterable(t) | Protocol::Sequence(t)) => {
            ty_contains_unknown_any_or_union(t)
        }
        TyKind::Dict(k, v, _) => {
            ty_contains_unknown_any_or_union(k) || ty_contains_unknown_any_or_union(v)
        }
        TyKind::Tuple(Tuple::Simple(ts)) => ts.iter().any(ty_contains_unknown_any_or_union),
        _ => false,
    }
}

fn needs_outer_fallback(db: &dyn crate::Db, ty: &Ty) -> bool {
    if ty.is_unknown() {
        return true;
    }
    if let Some(inner) = ty.unwrap_optional() {
        return needs_outer_fallback(db, &inner);
    }
    match ty.kind() {
        TyKind::List(elem) | TyKind::Depset(elem) => elem.is_unknown(),
        TyKind::Dict(k, v, _) => k.is_unknown() || v.is_unknown(),
        TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem)) => elem.is_unknown(),
        TyKind::BuiltinType(bt, None) => {
            matches!(bt.name(db).as_str(), "ctx" | "repository_ctx")
        }
        _ => false,
    }
}

fn attach_none_if_needed(ty: Ty, nullable: bool) -> Ty {
    if !nullable {
        return ty;
    }
    let already_nullable = match ty.kind() {
        TyKind::None => true,
        TyKind::Union(tys) => tys.iter().any(|t| matches!(t.kind(), TyKind::None)),
        _ => false,
    };
    if already_nullable {
        ty
    } else {
        Ty::union([ty, Ty::none()].into_iter())
    }
}

fn refine_inner_with_outer(
    db: &dyn crate::Db,
    inner_ty: Ty,
    outer_tys: Vec<Ty>,
    nullable: bool,
) -> Ty {
    if outer_tys.is_empty() {
        return inner_ty;
    }
    if let Some(inner) = inner_ty.unwrap_optional() {
        return attach_none_if_needed(refine_inner_with_outer(db, inner, outer_tys, false), true);
    }
    let outer_ty = merge_inferred_param_ty(db, None, None, false, outer_tys);
    if outer_ty.is_unknown() {
        return inner_ty;
    }
    if inner_ty.is_unknown() {
        return attach_none_if_needed(outer_ty, nullable);
    }
    match (inner_ty.kind(), outer_ty.kind()) {
        (TyKind::List(ie), TyKind::List(oe)) if ie.is_unknown() && is_concrete_ty(oe) => {
            attach_none_if_needed(Ty::list(oe.clone()), nullable)
        }
        (TyKind::List(ie), TyKind::Union(variants))
            if ie.is_unknown() && variants.iter().all(|v| matches!(v.kind(), TyKind::List(_))) =>
        {
            let elems: Vec<Ty> = variants
                .iter()
                .filter_map(|v| match v.kind() {
                    TyKind::List(oe) if is_concrete_ty(oe) => Some(oe.clone()),
                    _ => None,
                })
                .collect();
            if elems.is_empty() {
                inner_ty
            } else {
                attach_none_if_needed(Ty::list(Ty::union(elems.into_iter())), nullable)
            }
        }
        (TyKind::Depset(ie), TyKind::Depset(oe)) if ie.is_unknown() && is_concrete_ty(oe) => {
            attach_none_if_needed(Ty::depset(oe.clone()), nullable)
        }
        (TyKind::Depset(ie), TyKind::Union(variants))
            if ie.is_unknown()
                && variants
                    .iter()
                    .all(|v| matches!(v.kind(), TyKind::Depset(_))) =>
        {
            let elems: Vec<Ty> = variants
                .iter()
                .filter_map(|v| match v.kind() {
                    TyKind::Depset(oe) if is_concrete_ty(oe) => Some(oe.clone()),
                    _ => None,
                })
                .collect();
            if elems.is_empty() {
                inner_ty
            } else {
                attach_none_if_needed(Ty::depset(Ty::union(elems.into_iter())), nullable)
            }
        }
        (TyKind::Dict(ik, iv, _), TyKind::Dict(ok, ov, _))
            if (ik.is_unknown() || iv.is_unknown())
                && (is_concrete_ty(ok) || is_concrete_ty(ov)) =>
        {
            let k = if ik.is_unknown() { ok } else { ik };
            let v = if iv.is_unknown() { ov } else { iv };
            attach_none_if_needed(Ty::dict(k.clone(), v.clone(), None), nullable)
        }
        (TyKind::Dict(ik, iv, _), TyKind::Union(variants))
            if (ik.is_unknown() || iv.is_unknown())
                && variants
                    .iter()
                    .all(|v| matches!(v.kind(), TyKind::Dict(_, _, _))) =>
        {
            let mut ks = Vec::new();
            let mut vs = Vec::new();
            for v in variants {
                if let TyKind::Dict(ok, ov, _) = v.kind() {
                    if is_concrete_ty(ok) {
                        ks.push(ok.clone());
                    }
                    if is_concrete_ty(ov) {
                        vs.push(ov.clone());
                    }
                }
            }
            if ks.is_empty() && vs.is_empty() {
                inner_ty
            } else {
                let k = if ik.is_unknown() && !ks.is_empty() {
                    Ty::union(ks.into_iter())
                } else {
                    ik.clone()
                };
                let v = if iv.is_unknown() && !vs.is_empty() {
                    Ty::union(vs.into_iter())
                } else {
                    iv.clone()
                };
                attach_none_if_needed(Ty::dict(k, v, None), nullable)
            }
        }
        (
            TyKind::Protocol(Protocol::Iterable(ie) | Protocol::Sequence(ie)),
            TyKind::List(_)
            | TyKind::Dict(_, _, _)
            | TyKind::Tuple(_)
            | TyKind::String(_)
            | TyKind::Bytes
            | TyKind::Range
            | TyKind::Protocol(Protocol::Iterable(_) | Protocol::Sequence(_)),
        ) if ie.is_unknown() => attach_none_if_needed(outer_ty, nullable),
        (TyKind::BuiltinType(it, None), TyKind::BuiltinType(ot, Some(_))) if it == ot => outer_ty,
        _ => inner_ty,
    }
}
