//! Propagate assignment types through bindings and destructuring. Re-entry on the same
//! source uses a conservative fallback.

use either::Either;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::Severity;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstPtr;

use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Stmt;
use crate::def::scope::ExecutionScopeId;
use crate::display::DisplayWithDb;
use crate::module;
use crate::source_map;
use crate::typeck::FileExprId;
use crate::typeck::Protocol;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::resolve_type_ref;

impl TyContext<'_> {
    pub(super) fn infer_assign(
        &mut self,
        file: File,
        expr: ExprId,
        source: Option<ExprId>,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
    ) -> Ty {
        let cached_ty = self.cx.memo.file(file).type_of_expr.get(&expr).cloned();
        cached_ty.unwrap_or_else(|| {
            source
                .and_then(|source| {
                    let transient = self.infer_source_expr_assign(
                        file,
                        source,
                        expected_ty,
                        execution_scope,
                        Some(expr),
                    );
                    transient.or_else(|| self.cx.memo.file(file).type_of_expr.get(&expr).cloned())
                })
                .unwrap_or_else(|| self.unknown_ty())
        })
    }

    pub(super) fn infer_source_expr_assign(
        &mut self,
        file: File,
        source: ExprId,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
        target: Option<ExprId>,
    ) -> Option<Ty> {
        let key = FileExprId::new(file, source);
        if self.cx.memo.file(file).source_assign_done.contains(&source) {
            return None;
        }
        if !self.cx.source_assign_in_progress.insert(key) {
            return None;
        }
        let target_ty =
            self.infer_source_expr_assign_inner(file, source, expected_ty, execution_scope, target);
        self.cx.source_assign_in_progress.remove(&key);
        if self.cx.active_params.is_empty() && self.cx.flow_node_in_progress.is_empty() {
            self.cx
                .memo
                .file_mut(file)
                .source_assign_done
                .insert(source);
        }
        target_ty
    }

    fn infer_source_expr_assign_inner(
        &mut self,
        file: File,
        source: ExprId,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
        target: Option<ExprId>,
    ) -> Option<Ty> {
        // Find the parent assignment node. This can be either an assignment statement (`x = 0`), a `for` statement (`for x in 1, 2, 3`), or
        // a for comp clause in a list/dict comprehension (`[x + 1 for x in [1, 2, 3]]`).
        let db = self.db;
        let source_map = source_map(db, file);
        let source_ptr = source_map.expr_map_back.get(&source)?;
        let parent = source_ptr
            .to_node(&parse(db, file).syntax(db))
            .syntax()
            .parent()
            .unwrap();

        // Convert "Unbound" to "Unknown" in assignments to avoid confusion.
        let mut source_ty = self.infer_expr(file, source);
        if matches!(source_ty.kind(), TyKind::Unbound) {
            source_ty = self.unknown_ty();
        }

        // Handle standard assigments, e.g. `x, y = 1, 2`.
        if let Some(node) = ast::AssignStmt::cast(parent.clone()) {
            let ptr = AstPtr::new(&ast::Statement::Assign(node.clone()));
            let stmt = *source_map.stmt_map.get(&ptr).unwrap();
            let expected_ty = expected_ty.or_else(|| {
                match &module(db, file)[stmt] {
                    Stmt::Assign { type_ref, .. } => type_ref.as_ref().and_then(|type_ref| {
                        let (expected_ty, errors) =
                            resolve_type_ref(self, &type_ref.0, Some(InFile { file, value: stmt }));
                        if errors.is_empty() {
                            Some(expected_ty)
                        } else {
                            // Add TypeRef resolution errors.
                            for error in &errors {
                                self.add_diagnostic_for_range(
                                    file,
                                    Severity::Error,
                                    type_ref.1,
                                    None,
                                    error,
                                );
                            }
                            None
                        }
                    }),
                    _ => None,
                }
            });

            if let Some(lhs) = node.lhs() {
                let lhs_ptr = AstPtr::new(&lhs);
                let expr = source_map.expr_map.get(&lhs_ptr).unwrap();
                return self.assign_expr_source_ty(
                    file,
                    source,
                    *expr,
                    source_ty,
                    expected_ty,
                    execution_scope,
                    target,
                );
            }
        }

        // Handle assignments in "for" statements and comphrehensions.
        // e.g. `for x in 1, 2, 3` or `[x*y for x in range(5) for y in range(5)]`
        let targets = ast::ForStmt::cast(parent.clone())
            .and_then(|stmt| stmt.targets())
            .or_else(|| {
                ast::CompClauseFor::cast(parent).and_then(|comp_clause| comp_clause.targets())
            })?;
        let targets = targets
            .exprs()
            .map(|expr| source_map.expr_map.get(&AstPtr::new(&expr)).unwrap())
            .copied()
            .collect::<Vec<_>>();

        let raw_source_ty = source_ty;
        let source_ty = raw_source_ty.unwrap_optional().unwrap_or(raw_source_ty);
        let Some(sub_ty) = self.iterable_element_ty_for_for(&source_ty) else {
            self.add_expr_diagnostic_warning(
                file,
                source,
                None,
                format!("Type \"{}\" is not iterable", source_ty.display(db).alt()),
            );
            for expr in &targets {
                self.assign_expr_unknown_rec(file, *expr, execution_scope);
            }
            return target.map(|_| self.unknown_ty());
        };
        // A list can contain an unbound name even though the iterable
        // itself is bound. The source already reports the error. Assigning
        // Unbound to the loop target would also flag its definition and
        // each later read, depending on which expression was queried first.
        let sub_ty = if sub_ty.is_unbound() {
            self.unknown_ty()
        } else {
            sub_ty
        };
        if targets.len() == 1 {
            self.assign_expr_source_ty(
                file,
                targets[0],
                targets[0],
                sub_ty,
                None,
                execution_scope,
                target,
            )
        } else {
            self.assign_exprs_source_ty(file, source, &targets, sub_ty, execution_scope, target)
        }
    }

    fn iterable_element_ty_for_for(&self, source_ty: &Ty) -> Option<Ty> {
        match source_ty.kind() {
            TyKind::List(ty)
            | TyKind::Tuple(Tuple::Variable(ty))
            | TyKind::Protocol(Protocol::Iterable(ty) | Protocol::Sequence(ty)) => Some(ty.clone()),
            TyKind::Tuple(Tuple::Simple(tys)) => Some(Ty::union(tys.iter().cloned())),
            TyKind::Dict(key_ty, _, _) => Some(key_ty.clone()),
            TyKind::Any => Some(self.any_ty()),
            TyKind::Range => Some(self.int_ty()),
            TyKind::StringElems => Some(self.string_ty()),
            TyKind::BytesElems => Some(self.int_ty()),
            TyKind::Unknown => Some(self.unknown_ty()),
            TyKind::Union(tys) => {
                let mut elem_tys = Vec::new();
                for variant in tys {
                    if matches!(variant.kind(), TyKind::None) {
                        continue;
                    }
                    elem_tys.push(self.iterable_element_ty_for_for(variant)?);
                }
                if elem_tys.is_empty() {
                    None
                } else {
                    Some(Ty::union(elem_tys.into_iter()))
                }
            }
            _ => None,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn assign_expr_source_ty(
        &mut self,
        file: File,
        root: ExprId,
        expr: ExprId,
        source_ty: Ty,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
        target: Option<ExprId>,
    ) -> Option<Ty> {
        match module(self.db, file).exprs.get(expr).unwrap() {
            Expr::Name { name } => {
                if execution_scope != ExecutionScopeId::Module || name.as_str().starts_with('_') {
                    self.cx
                        .memo
                        .file_mut(file)
                        .definition_is_used
                        .entry(Either::Left(expr))
                        .or_insert(false);
                }
                // If we have an expected type from a type comment, use that.
                // We also emit any error if the source and expected types aren't compatible.
                if let Some(expected_ty) = expected_ty {
                    if !assign_tys(self.db, &source_ty, &expected_ty) {
                        self.add_expr_diagnostic_error(
                            file,
                            root,
                            format!(
                                "Expression of type \"{}\" cannot be assigned to variable of type \"{}\"",
                                source_ty.display(self.db).alt(),
                                expected_ty.display(self.db).alt()
                            ),
                        );
                    }
                    let assigned = self.set_expr_type(file, expr, expected_ty);
                    (target == Some(expr)).then_some(assigned)
                } else {
                    let is_empty_container = matches!(source_ty.kind(), TyKind::List(e) if e.is_unknown())
                        || matches!(
                            source_ty.kind(),
                            TyKind::Dict(k, v, _) if k.is_unknown() && v.is_unknown()
                        );
                    if is_empty_container {
                        let active_param_in_same_scope = matches!(execution_scope, ExecutionScopeId::Def(def_stmt)
                        if self.cx.active_params.iter().any(|ap| {
                            ap.file == file
                                && module(self.db, file)
                                    .param_to_def_stmt
                                    .get(&ap.param)
                                    .is_some_and(|(s, _)| *s == def_stmt)
                        }));
                        if active_param_in_same_scope {
                            return (target == Some(expr)).then_some(source_ty);
                        }
                        let refined = self.refine_empty_container_from_mutations(
                            file,
                            expr,
                            name,
                            source_ty,
                            execution_scope,
                        );
                        let still_empty = matches!(refined.kind(), TyKind::List(e) if e.is_unknown())
                            || matches!(
                                refined.kind(),
                                TyKind::Dict(k, v, _) if k.is_unknown() && v.is_unknown()
                            );
                        if !self.cx.active_params.is_empty() && still_empty {
                            return (target == Some(expr)).then_some(refined);
                        }
                        let assigned = self.set_expr_type(file, expr, refined);
                        (target == Some(expr)).then_some(assigned)
                    } else {
                        let assigned = self.set_expr_type(file, expr, source_ty);
                        (target == Some(expr)).then_some(assigned)
                    }
                }
            }
            Expr::List { exprs } | Expr::Tuple { exprs } => {
                self.assign_exprs_source_ty(file, root, exprs, source_ty, execution_scope, target)
            }
            Expr::Paren { expr } => self.assign_expr_source_ty(
                file,
                root,
                *expr,
                source_ty,
                None,
                execution_scope,
                target,
            ),
            _ => None,
        }
    }

    fn assign_exprs_source_ty(
        &mut self,
        file: File,
        root: ExprId,
        exprs: &[ExprId],
        source_ty: Ty,
        execution_scope: ExecutionScopeId,
        target: Option<ExprId>,
    ) -> Option<Ty> {
        let mut found = None;
        match source_ty.kind() {
            TyKind::List(ty) | TyKind::Tuple(Tuple::Variable(ty)) => {
                for expr in exprs.iter().copied() {
                    if let Some(t) = self.assign_expr_source_ty(
                        file,
                        root,
                        expr,
                        ty.clone(),
                        None,
                        execution_scope,
                        target,
                    ) {
                        found = Some(t);
                    }
                }
            }
            TyKind::Tuple(Tuple::Simple(tys)) => {
                let pairs = exprs.iter().copied().zip(tys.iter());
                for (expr, ty) in pairs {
                    if let Some(t) = self.assign_expr_source_ty(
                        file,
                        root,
                        expr,
                        ty.clone(),
                        None,
                        execution_scope,
                        target,
                    ) {
                        found = Some(t);
                    }
                }
                if exprs.len() != tys.len() {
                    if exprs.len() > tys.len() {
                        for expr in &exprs[tys.len()..] {
                            self.assign_expr_unknown_rec(file, *expr, execution_scope);
                        }
                    }
                    self.add_expr_diagnostic_error(
                        file,
                        root,
                        format!(
                            "Tuple size mismatch, {} on left-hand side and {} on right-hand side",
                            exprs.len(),
                            tys.len(),
                        ),
                    );
                }
            }
            TyKind::Union(variants) => {
                let mut per_slot: Vec<Vec<Ty>> = vec![Vec::new(); exprs.len()];
                let mut all_ok = true;
                for variant in variants {
                    match variant.kind() {
                        TyKind::Tuple(Tuple::Simple(vtys)) if vtys.len() == exprs.len() => {
                            for (slot, vty) in per_slot.iter_mut().zip(vtys.iter()) {
                                slot.push(vty.clone());
                            }
                        }
                        TyKind::List(elem) | TyKind::Tuple(Tuple::Variable(elem)) => {
                            for slot in &mut per_slot {
                                slot.push(elem.clone());
                            }
                        }
                        TyKind::Any | TyKind::Unknown => {
                            for slot in &mut per_slot {
                                slot.push(self.unknown_ty());
                            }
                        }
                        _ => {
                            all_ok = false;
                            break;
                        }
                    }
                }
                if all_ok {
                    for (expr, slot_tys) in exprs.iter().copied().zip(per_slot) {
                        let slot_ty = if slot_tys.is_empty() {
                            self.unknown_ty()
                        } else {
                            Ty::union(slot_tys.into_iter())
                        };
                        if let Some(t) = self.assign_expr_source_ty(
                            file,
                            root,
                            expr,
                            slot_ty,
                            None,
                            execution_scope,
                            target,
                        ) {
                            found = Some(t);
                        }
                    }
                } else {
                    self.add_expr_diagnostic_warning(
                        file,
                        root,
                        None,
                        format!(
                            "Type \"{}\" is not iterable",
                            source_ty.display(self.db).alt()
                        ),
                    );
                    for expr in exprs {
                        self.assign_expr_unknown_rec(file, *expr, execution_scope);
                        if target == Some(*expr) {
                            found = Some(self.unknown_ty());
                        }
                    }
                }
            }
            TyKind::Any | TyKind::Unknown => {
                for expr in exprs.iter().copied() {
                    if let Some(t) = self.assign_expr_source_ty(
                        file,
                        root,
                        expr,
                        self.unknown_ty(),
                        None,
                        execution_scope,
                        target,
                    ) {
                        found = Some(t);
                    }
                }
            }
            _ => {
                self.add_expr_diagnostic_warning(
                    file,
                    root,
                    None,
                    format!(
                        "Type \"{}\" is not iterable",
                        source_ty.display(self.db).alt()
                    ),
                );
                for expr in exprs {
                    self.assign_expr_unknown_rec(file, *expr, execution_scope);
                    if target == Some(*expr) {
                        found = Some(self.unknown_ty());
                    }
                }
            }
        }
        found
    }

    fn assign_expr_unknown_rec(
        &mut self,
        file: File,
        expr: ExprId,
        execution_scope: ExecutionScopeId,
    ) {
        let module = module(self.db, file);
        let node = &module[expr];
        self.set_expr_type(file, expr, self.unknown_ty());

        match node {
            Expr::Name { name }
                if execution_scope != ExecutionScopeId::Module
                    || name.as_str().starts_with('_') =>
            {
                self.cx
                    .memo
                    .file_mut(file)
                    .definition_is_used
                    .entry(Either::Left(expr))
                    .or_insert(false);
            }
            _ => node.walk_child_exprs(|expr| {
                self.assign_expr_unknown_rec(file, expr, execution_scope);
            }),
        }
    }
}
