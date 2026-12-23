//! Infer parameter constraints from expressions, aliases and local control flow.

use either::Either;
use pesto_common::File;
use pesto_syntax::ast::ArithAssignOp;
use pesto_syntax::ast::ArithOp;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::BitwiseOp;
use pesto_syntax::ast::LogicOp;
use rustc_hash::FxHashSet;

use super::ParamArgKey;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::ParamId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::typeck::Protocol;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::builtins::builtin_types;

const MAX_ALIAS_DEPTH: usize = 3;

impl TyContext<'_> {
    pub(super) fn param_body_tys(
        &mut self,
        file: File,
        module: &crate::def::Module,
        param: ParamId,
        param_name: &Name,
        def_stmt: Option<StmtId>,
        has_none_default: bool,
    ) -> Vec<Ty> {
        let mut body_tys = Vec::new();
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
                        has_none_default && &cur_name == param_name,
                        stmts,
                        &mut body_tys,
                    );
                    if depth < MAX_ALIAS_DEPTH {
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
            self.collect_param_usage_tys_expr(file, module, param_name, *body, &mut body_tys);
        }

        body_tys
    }

    pub(in crate::typeck::infer) fn collect_param_usage_tys(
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
}

pub(in crate::typeck::infer) fn is_name_expr(
    module: &crate::def::Module,
    expr: ExprId,
    target: &Name,
) -> bool {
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

pub(in crate::typeck::infer) fn infer_param_from_add_operand(other: &TyKind) -> Option<Ty> {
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

pub(in crate::typeck::infer) fn infer_param_from_binary_op(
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
