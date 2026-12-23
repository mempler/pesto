//! Find aliases, key access, mutations and forwarded calls within one function body.

use either::Either;
use pesto_common::InFile;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::BinaryOp;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::MAX_FORWARDING_DEPTH;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Literal;
use crate::def::Param;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::scope::FunctionDef;
use crate::module;

pub(in crate::typeck::infer) struct ForwardedKwargsCall {
    pub(in crate::typeck::infer) callee: ExprId,
    pub(in crate::typeck::infer) explicit_kws: SmallVec<[Name; 4]>,
}

impl ForwardedKwargsCall {
    pub(super) fn explicit_with(&self, parent: &[Name]) -> SmallVec<[Name; 4]> {
        let mut names: SmallVec<[Name; 4]> = parent.iter().cloned().collect();
        for name in &self.explicit_kws {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }
}

pub(in crate::typeck::infer) struct KwargsBodyKeys {
    pub(in crate::typeck::infer) accessed_keys: FxHashSet<Name>,
    pub(super) mutated_keys: FxHashSet<Name>,
}

/// The two passes (key uses and forwarded calls) share aliases. Keep them
/// separate so callers that only need forwarded calls can skip key analysis.
pub(in crate::typeck::infer) struct KwargsBody<'a> {
    module: &'a crate::def::Module,
    stmts: &'a [StmtId],
    pub(super) aliases: FxHashSet<Name>,
}

impl<'a> KwargsBody<'a> {
    pub(in crate::typeck::infer) fn new(
        module: &'a crate::def::Module,
        stmts: &'a [StmtId],
        kw_name: &Name,
    ) -> Self {
        Self {
            module,
            stmts,
            aliases: collect_kwargs_aliases(module, stmts, kw_name),
        }
    }

    /// Mark each definition before scanning for **kwargs, even when it has none.
    pub(super) fn for_callee(
        db: &'a dyn crate::Db,
        def: &FunctionDef,
        depth: usize,
        visited: &mut FxHashSet<InFile<StmtId>>,
    ) -> Option<(pesto_common::File, Self)> {
        if depth >= MAX_FORWARDING_DEPTH {
            return None;
        }
        let stmt = def.stmt(db)?;
        if !visited.insert(stmt) {
            return None;
        }
        let file = def.func().file(db);
        let module = module(db, file);
        let name = def
            .func()
            .params(db)
            .iter()
            .find_map(|p| match &module[*p] {
                Param::KwargsDict { name, .. } if !name.is_missing() => Some(name),
                _ => None,
            })?;
        let Stmt::Def { stmts, .. } = &module[stmt.value] else {
            return None;
        };
        Some((file, Self::new(module, stmts, name)))
    }

    pub(in crate::typeck::infer) fn forwarding_calls(&self) -> Vec<ForwardedKwargsCall> {
        let mut calls = Vec::new();
        collect_kwargs_forwarding_calls_stmts(self.module, self.stmts, &self.aliases, &mut calls);
        calls
    }

    pub(in crate::typeck::infer) fn keys(&self, db: &dyn crate::Db) -> KwargsBodyKeys {
        let mut keys = KwargsBodyKeys {
            accessed_keys: FxHashSet::default(),
            mutated_keys: FxHashSet::default(),
        };
        collect_kwargs_body_keys_stmts(db, self.module, self.stmts, &self.aliases, &mut keys);
        keys
    }
}

pub(super) fn literal_string_from_expr<'a>(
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

pub(super) fn is_kwargs_name(
    expr: ExprId,
    module: &crate::def::Module,
    names: &FxHashSet<Name>,
) -> bool {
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
    }
    if !matches!(&module[expr], Expr::Lambda { .. }) {
        module[expr].walk_child_exprs(|child| {
            collect_kwargs_forwarding_calls_expr(module, child, aliases, out);
        });
    }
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
            module[expr].walk_child_exprs(|child| {
                collect_kwargs_body_keys_expr(db, module, child, aliases, out);
            });
        }
        Expr::Lambda { .. } => {}
        other => {
            other.walk_child_exprs(|child| {
                collect_kwargs_body_keys_expr(db, module, child, aliases, out);
            });
        }
    }
}
