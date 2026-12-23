//! Statement checking, reachability and diagnostic construction. Runs once per checked file
//! after expression and parameter inference.

use either::Either;
use pesto_common::Diagnostic;
use pesto_common::DiagnosticTag;
use pesto_common::File;
use pesto_common::FileRange;
use pesto_common::InFile;
use pesto_common::Severity;
use pesto_common::line_index;
use pesto_common::parse;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;

use crate::Name;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::codeflow::code_flow_graph;
use crate::def::scope::ExecutionScopeId;
use crate::def::scope::ScopeHirId;
use crate::def::scope::module_scopes;
use crate::display::DisplayWithDb;
use crate::module;
use crate::source_map;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::resolve_type_ref;

impl TyContext<'_> {
    fn infer_all_exprs(&mut self, file: File) {
        for (expr, _) in &module(self.db, file).exprs {
            self.infer_expr(file, expr);
        }
    }

    fn infer_all_params(&mut self, file: File) {
        for (param, _) in &module(self.db, file).params {
            self.infer_param(file, param);
        }
    }

    fn walk_stmts(&mut self, file: File, stmts: &[StmtId]) {
        if stmts.is_empty() {
            return;
        }

        if !self.shared_state.options.use_code_flow_analysis {
            for stmt in stmts {
                self.walk_stmt(file, *stmt);
            }
            return;
        }

        let cfg = code_flow_graph(self.db, file).cfg(self.db);
        let mut prev_flow_node_or_unreachable = {
            self.walk_stmt(file, stmts[0]);
            if let Some(flow_node_id) = cfg.hir_to_flow_node.get(&ScopeHirId::Stmt(stmts[0])) {
                Either::Left(*flow_node_id)
            } else {
                Either::Right(stmts[0])
            }
        };

        for stmt in &stmts[1..] {
            self.walk_stmt(file, *stmt);

            if let Either::Left(prev_flow_node) = prev_flow_node_or_unreachable {
                // Check for reachability.
                match cfg.hir_to_flow_node.get(&ScopeHirId::Stmt(*stmt)) {
                    Some(flow_node_id) => {
                        prev_flow_node_or_unreachable =
                            if self.exists_flow_path(cfg, file, *flow_node_id, prev_flow_node) {
                                Either::Left(*flow_node_id)
                            } else {
                                Either::Right(*stmt)
                            }
                    }
                    None => prev_flow_node_or_unreachable = Either::Right(*stmt),
                }
            }
        }

        if let Either::Right(unreachable_start) = prev_flow_node_or_unreachable {
            let unreachable_end = stmts[stmts.len() - 1];
            let source_map = source_map(self.db, file);
            if let Some(start) = source_map.stmt_map_back.get(&unreachable_start)
                && let Some(end) = source_map.stmt_map_back.get(&unreachable_end)
            {
                let start = start.syntax_node_ptr().text_range().start();
                let end = end.syntax_node_ptr().text_range().end();
                self.add_diagnostic_for_range(
                    file,
                    Severity::Warning,
                    TextRange::new(start, end),
                    Some(vec![DiagnosticTag::Unnecessary]),
                    "Code is unreachable".to_string(),
                );
            }
        }
    }

    fn walk_stmt(&mut self, file: File, stmt: StmtId) {
        let module = module(self.db, file);

        match &module[stmt] {
            Stmt::Load { load_stmt, items } => {
                self.resolve_load_stmt(file, *load_stmt);
                for load_item in items.iter().copied() {
                    self.infer_load_item(file, load_item);
                }
            }
            Stmt::Assign { lhs, rhs, .. } => match &module[*lhs] {
                Expr::Index { .. } => {
                    let lhs_ty = self.infer_expr(file, *lhs);
                    let rhs_ty = self.infer_expr(file, *rhs);
                    if !assign_tys(self.db, &rhs_ty, &lhs_ty) {
                        self.add_expr_diagnostic_error(
                            file,
                            *lhs,
                            format!(
                                "Cannot use value of type \"{}\" as type \"{}\" in assignment",
                                rhs_ty.display(self.db).alt(),
                                lhs_ty.display(self.db).alt()
                            ),
                        );
                    }
                }
                Expr::Dot { expr, field } => {
                    let ty = self.infer_expr(file, *expr);
                    if matches!(
                        ty.kind(),
                        TyKind::Struct(_)
                            | TyKind::Provider(_)
                            | TyKind::BuiltinType(_, _)
                            | TyKind::Depset(_)
                    ) {
                        self.add_expr_diagnostic_error(
                            file,
                            *lhs,
                            format!(
                                "Cannot assign to field \"{}\" for immutable type \"{}\"",
                                field.as_str(),
                                ty.display(self.db).alt()
                            ),
                        );
                    } else if let Some(name) = ty
                        .fields(self.db)
                        .and_then(|mut fields| fields.find(|(el, _)| &el.name(self.db) == field))
                        .and_then(|(field, ty)| {
                            if matches!(
                                ty.kind(),
                                TyKind::Function(_)
                                    | TyKind::BuiltinFunction(_)
                                    | TyKind::IntrinsicFunction(_, _)
                            ) {
                                Some(field.name(self.db))
                            } else {
                                None
                            }
                        })
                    {
                        self.add_expr_diagnostic_error(
                            file,
                            *lhs,
                            format!(
                                "Cannot reassign to method \"{}\" of type \"{}\"",
                                name,
                                ty.display(self.db).alt()
                            ),
                        );
                    }
                }
                _ => {}
            },
            Stmt::Def { func, stmts } => {
                self.walk_stmts(file, stmts);
                if let Some(ret_type_ref) = func.ret_type_ref(self.db) {
                    let expected_ret_ty =
                        resolve_type_ref(self, &ret_type_ref, Some(InFile { file, value: stmt })).0;
                    if !matches!(expected_ret_ty.kind(), TyKind::Unknown | TyKind::Any) {
                        self.check_return_stmts(file, stmts, &expected_ret_ty);
                        if self.shared_state.options.preview_diagnostics
                            && !assign_tys(self.db, &self.none_ty(), &expected_ret_ty)
                            && !self.stmts_definitely_terminate(file, module, stmts)
                            && let Some(range) = self.function_name_range(file, stmt)
                        {
                            self.add_diagnostic_for_range(
                                file,
                                Severity::Error,
                                range,
                                None,
                                format!(
                                    "Function can return None implicitly, but the declared return type is \"{}\"",
                                    expected_ret_ty.display(self.db).alt(),
                                ),
                            );
                        }
                    }
                }
            }
            Stmt::For { stmts, .. } => {
                self.walk_stmts(file, stmts);
            }
            Stmt::If {
                if_stmts,
                elif_or_else_stmts,
                ..
            } => {
                self.walk_stmts(file, if_stmts);
                match elif_or_else_stmts {
                    Some(Either::Left(stmt)) => self.walk_stmt(file, *stmt),
                    Some(Either::Right(stmts)) => self.walk_stmts(file, stmts),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn function_name_range(&self, file: File, stmt: StmtId) -> Option<TextRange> {
        let ptr = source_map(self.db, file).stmt_map_back.get(&stmt)?;
        let node = ptr
            .syntax_node_ptr()
            .try_to_node(&parse(self.db, file).syntax(self.db))?;
        Some(ast::DefStmt::cast(node)?.name()?.syntax().text_range())
    }

    fn check_return_stmts(&mut self, file: File, stmts: &[StmtId], expected_ret_ty: &Ty) {
        for stmt in stmts.iter().copied() {
            match module(self.db, file)[stmt].clone() {
                Stmt::Return { expr } => {
                    let actual_ty = match expr {
                        Some(expr) => self.infer_expr(file, expr),
                        None => self.none_ty(),
                    };
                    if !assign_tys(self.db, &actual_ty, expected_ret_ty) {
                        let message = format!(
                            "Return value of type \"{}\" is not assignable to declared return type \"{}\"",
                            actual_ty.display(self.db).alt(),
                            expected_ret_ty.display(self.db).alt(),
                        );
                        if let Some(expr) = expr {
                            self.add_expr_diagnostic_error(file, expr, message);
                        } else if let Some(ptr) = source_map(self.db, file).stmt_map_back.get(&stmt)
                        {
                            self.add_diagnostic_for_range(
                                file,
                                Severity::Error,
                                ptr.syntax_node_ptr().text_range(),
                                None,
                                message,
                            );
                        }
                    }
                }
                Stmt::If {
                    if_stmts,
                    elif_or_else_stmts,
                    ..
                } => {
                    self.check_return_stmts(file, &if_stmts, expected_ret_ty);
                    match elif_or_else_stmts {
                        Some(Either::Left(elif_stmt)) => {
                            self.check_return_stmts(file, &[elif_stmt], expected_ret_ty);
                        }
                        Some(Either::Right(else_stmts)) => {
                            self.check_return_stmts(file, &else_stmts, expected_ret_ty);
                        }
                        None => {}
                    }
                }
                Stmt::For { stmts, .. } => {
                    self.check_return_stmts(file, &stmts, expected_ret_ty);
                }
                Stmt::Def { .. } => {}
                _ => {}
            }
        }
    }

    fn report_unused_definitions(&mut self, file: File) {
        for (expr, name) in module(self.db, file).exprs.iter().filter_map(|(id, expr)| {
            if let Expr::Name { name } = expr {
                Some((id, name))
            } else {
                None
            }
        }) {
            // Don't report assignments to the placeholder "_" as unused.
            if name.as_str() == "_" {
                continue;
            }

            if matches!(
                self.cx
                    .memo
                    .file(file)
                    .definition_is_used
                    .get(&Either::Left(expr)),
                Some(false)
            ) {
                self.add_expr_diagnostic_warning(
                    file,
                    expr,
                    Some(vec![DiagnosticTag::Unnecessary]),
                    format!("\"{}\" is not accessed", name.as_str()),
                );
            }
        }

        for (stmt, name) in module(self.db, file)
            .stmts
            .iter()
            .filter_map(|(id, stmt)| match stmt {
                Stmt::Def { func, .. } => {
                    let name = func.name(self.db);
                    if name.is_missing() {
                        None
                    } else {
                        Some((id, name))
                    }
                }
                _ => None,
            })
        {
            if !self
                .cx
                .memo
                .file(file)
                .definition_is_used
                .contains_key(&Either::Right(stmt))
            {
                fn maybe_add_diagnostic(
                    tcx: &mut TyContext<'_>,
                    file: File,
                    stmt: StmtId,
                    name: &Name,
                ) -> Option<()> {
                    // Don't report exported functions as unused.
                    let scopes = module_scopes(tcx.db, file).scopes(tcx.db);
                    let scope = scopes.scopes_by_hir_id.get(&ScopeHirId::Stmt(stmt))?;
                    if scopes.scopes[*scope].execution_scope == ExecutionScopeId::Module
                        && !name.as_str().starts_with('_')
                    {
                        return None;
                    }

                    let range = tcx.function_name_range(file, stmt)?;
                    tcx.add_diagnostic_for_range(
                        file,
                        Severity::Warning,
                        range,
                        Some(vec![DiagnosticTag::Unnecessary]),
                        format!("\"{}\" is not accessed", name.as_str()),
                    );
                    Some(())
                }

                maybe_add_diagnostic(self, file, stmt, &name);
            }
        }
    }

    /// A complete check is published together with its export summary.
    /// A hover or a partially inferred file alone cannot satisfy this test.
    pub fn has_checked_file(&self, file: File) -> bool {
        self.cx.memo.file(file).exports.is_some()
    }

    pub fn diagnostics_for_file(&mut self, file: File) -> Vec<Diagnostic> {
        let module = module(self.db, file);

        if self
            .cx
            .memo
            .files
            .get(&file)
            .is_some_and(|result| result.exports.is_some())
        {
            self.cx.stats.file_hits += 1;
        } else {
            self.cx.stats.file_misses += 1;
            self.infer_all_exprs(file);
            self.infer_all_params(file);
            self.walk_stmts(file, &module.top_level);

            if !self.shared_state.options.allow_unused_definitions {
                self.report_unused_definitions(file);
            }
            self.remember_bindings(file);
            let exports = self.export_summary(file);
            self.cx.memo.files.entry(file).or_default().exports = Some(exports.into());
        }

        self.cx.flush_diagnostics();
        self.cx.memo.files[&file].diagnostics.to_vec()
    }

    pub(super) fn add_expr_diagnostic_warning<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        self.add_expr_diagnostic_with_severity(file, expr, Severity::Warning, tags, message);
    }

    pub(super) fn add_expr_diagnostic_error<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        message: T,
    ) {
        self.add_expr_diagnostic_with_severity(file, expr, Severity::Error, None, message);
    }

    fn add_expr_diagnostic_with_severity<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        severity: Severity,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        let Some(ptr) = source_map(self.db, file).expr_map_back.get(&expr) else {
            return;
        };
        let range = ptr.syntax_node_ptr().text_range();
        self.add_diagnostic_for_range(file, severity, range, tags, message);
    }

    pub(super) fn add_expr_diagnostic_error_ty<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        message: T,
    ) -> Ty {
        self.add_expr_diagnostic_error(file, expr, message);
        self.unknown_ty()
    }

    pub(super) fn add_expr_diagnostic_warning_ty<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        message: T,
    ) -> Ty {
        self.add_expr_diagnostic_warning(file, expr, None, message);
        self.unknown_ty()
    }

    pub(super) fn add_diagnostic_for_range<T: Into<String>>(
        &mut self,
        file: File,
        severity: Severity,
        range: TextRange,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        let ignored = &module(self.db, file).type_ignore_comment_lines;
        if !ignored.is_empty() {
            let index = line_index(self.db, file);
            let start = index.line_col(range.start()).line;
            let end = index.line_col(range.end()).line;
            if (start..=end).any(|line| ignored.contains(&line)) {
                return;
            }
        }

        self.cx.pending.entry(file).or_default().push(Diagnostic {
            message: message.into(),
            severity,
            range: FileRange {
                file_id: file.id(self.db),
                range,
            },
            tags,
        });
    }
}
