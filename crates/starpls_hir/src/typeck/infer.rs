use std::sync::Arc;

use either::Either;
use rustc_hash::FxHashSet;
use smallvec::smallvec;
use smallvec::SmallVec;
use starpls_common::line_index;
use starpls_common::parse;
use starpls_common::Diagnostic;
use starpls_common::DiagnosticTag;
use starpls_common::File;
use starpls_common::FileRange;
use starpls_common::InFile;
use starpls_common::Severity;
use starpls_syntax::ast::ArithAssignOp;
use starpls_syntax::ast::ArithOp;
use starpls_syntax::ast::AssignOp;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstPtr;
use starpls_syntax::ast::BinaryOp;
use starpls_syntax::ast::BitwiseOp;
use starpls_syntax::ast::LogicOp;
use starpls_syntax::ast::UnaryOp;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;

use crate::def::codeflow::code_flow_graph;
use crate::def::codeflow::CodeFlowGraph;
use crate::def::codeflow::FlowNode;
use crate::def::codeflow::FlowNodeId;
use crate::def::resolver::Export;
use crate::def::resolver::Resolver;
use crate::def::scope::module_scopes;
use crate::def::scope::ExecutionScopeId;
use crate::def::scope::FunctionDef;
use crate::def::scope::LoadItemDef;
use crate::def::scope::ParameterDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::def::scope::VariableDef;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::InternedString;
use crate::def::Literal;
use crate::def::LoadItem;
use crate::def::LoadItemId;
use crate::def::LoadStmt;
use crate::def::Param;
use crate::def::ParamId;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::display::DisplayWithDb;
use crate::module;
use crate::source_map;
use crate::typeck::assign_tys;
use crate::typeck::builtins::builtin_types;
use crate::typeck::builtins::collect_iterable_elem_tys;
use crate::typeck::builtins::common_attributes_query;
use crate::typeck::call::Slot;
use crate::typeck::call::SlotProvider;
use crate::typeck::call::Slots;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::intrinsics::IntrinsicTypes;
use crate::typeck::resolve_builtin_type_ref;
use crate::typeck::resolve_builtin_type_ref_opt;
use crate::typeck::resolve_type_ref;
use crate::typeck::resolve_type_ref_opt;
use crate::typeck::CodeFlowCacheKey;
use crate::typeck::DictLiteral;
use crate::typeck::FileExprId;
use crate::typeck::FileLoadItemId;
use crate::typeck::FileLoadStmt;
use crate::typeck::FileParamId;
use crate::typeck::Protocol;
use crate::typeck::Provider;
use crate::typeck::RuleKind;
use crate::typeck::Struct;
use crate::typeck::Substitution;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyData;
use crate::typeck::TyKind;
use crate::typeck::TypeRef;
use crate::typeck::TypecheckCancelled;
use crate::Name;

impl TyContext<'_> {
    fn infer_all_exprs(&mut self, file: File) {
        for (expr, _) in module(self.db, file).exprs.iter() {
            self.infer_expr(file, expr);
        }
    }

    fn infer_all_params(&mut self, file: File) {
        for (param, _) in module(self.db, file).params.iter() {
            self.infer_param(file, param);
        }
    }

    fn walk_stmts(&mut self, file: File, stmts: &[StmtId]) {
        if stmts.is_empty() {
            return;
        }

        if !self.shared_state.options.use_code_flow_analysis {
            for stmt in stmts.iter() {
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

        for stmt in stmts[1..].iter() {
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
            if let Some((start, end)) =
                source_map
                    .stmt_map_back
                    .get(&unreachable_start)
                    .and_then(|start| {
                        source_map.stmt_map_back.get(&unreachable_end).map(|end| {
                            (
                                start.syntax_node_ptr().text_range().start(),
                                end.syntax_node_ptr().text_range().end(),
                            )
                        })
                    })
            {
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

            if let Some(false) = self.cx.definition_is_used.get(&InFile {
                file,
                value: Either::Left(expr),
            }) {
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
            if !self.cx.definition_is_used.contains_key(&InFile {
                file,
                value: Either::Right(stmt),
            }) {
                fn maybe_add_diagnostic(
                    tcx: &mut TyContext,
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

                    let ptr = source_map(tcx.db, file).stmt_map_back.get(&stmt)?;
                    let node = ptr
                        .syntax_node_ptr()
                        .try_to_node(&parse(tcx.db, file).syntax(tcx.db))?;
                    let def_stmt = ast::DefStmt::cast(node)?;
                    let name_node = def_stmt.name()?;

                    tcx.add_diagnostic_for_range(
                        file,
                        Severity::Warning,
                        name_node.syntax().text_range(),
                        Some(vec![DiagnosticTag::Unnecessary]),
                        format!("\"{}\" is not accessed", name.as_str()),
                    );
                    Some(())
                }

                maybe_add_diagnostic(self, file, stmt, &name);
            }
        }
    }

    pub fn diagnostics_for_file(&mut self, file: File) -> Vec<Diagnostic> {
        let module = module(self.db, file);

        self.infer_all_exprs(file);
        self.infer_all_params(file);
        self.walk_stmts(file, &module.top_level);

        if !self.shared_state.options.allow_unused_definitions {
            self.report_unused_definitions(file);
        }

        let line_index = line_index(self.db, file);
        self.cx
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                if diagnostic.range.file_id != file.id(self.db) {
                    return false;
                }
                let start_line = line_index.line_col(diagnostic.range.range.start()).line;
                let end_line = line_index.line_col(diagnostic.range.range.end()).line;
                (start_line..=end_line)
                    .all(|line| !module.type_ignore_comment_lines.contains(&line))
            })
            .cloned()
            .collect()
    }

    fn unwind_if_cancelled(&self) {
        if self.shared_state.cancelled.load() {
            TypecheckCancelled.throw();
        }
    }

    pub(crate) fn infer_expr(&mut self, file: File, expr: ExprId) -> Ty {
        if let Some(ty) = self
            .cx
            .type_of_expr
            .get(&FileExprId::new(file, expr))
            .cloned()
        {
            return ty;
        }

        self.unwind_if_cancelled();

        let db = self.db;
        let curr_module = module(db, file);
        let ty = match &curr_module[expr] {
            Expr::Name { name } => {
                let ty = self
                    .infer_name(file, name, expr)
                    .unwrap_or_else(|| self.unbound_ty());

                // Report unbound and possibly unbound variables.
                if ty.is_unbound() {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!("\"{}\" is not defined", name.as_str()),
                    );
                } else if ty.is_possibly_unbound() {
                    self.add_expr_diagnostic_error(
                        file,
                        expr,
                        format!("\"{}\" is possibly unbound", name.as_str()),
                    )
                }
                ty
            }
            Expr::List { exprs } => {
                // Determine the full type of the list. If all of the specified elements are of the same type T, then
                // we assign the list the type `list[T]`. Otherwise, we assign it the type `list[Unknown]`.
                TyKind::List(self.get_common_type(file, exprs.iter().cloned(), self.unknown_ty()))
                    .intern()
            }
            Expr::ListComp { expr, .. } => TyKind::List(self.infer_expr(file, *expr)).intern(),
            Expr::Dict { entries } => {
                // Determine the list of known string keys from the entries (up to 256 so large
                // rule `attrs = {...}` dicts still retain all attribute types).
                let known_keys = if entries.len() <= 256 {
                    entries
                        .iter()
                        .filter_map(|entry| match &curr_module[entry.key] {
                            Expr::Literal {
                                literal: Literal::String(s),
                            } => Some((*s, self.infer_expr(file, entry.value))),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };

                let (key_ty, value_ty) = if entries.is_empty() {
                    (Ty::unknown(), Ty::unknown())
                } else if entries.len() > 32 {
                    let key_ty = if known_keys.len() == entries.len() {
                        self.string_ty()
                    } else {
                        Ty::unknown()
                    };
                    (key_ty, Ty::unknown())
                } else {
                    let key_ty =
                        Ty::union(entries.iter().map(|entry| self.infer_expr(file, entry.key)));
                    let value_ty = self.get_common_type(
                        file,
                        entries.iter().map(|entry| entry.value),
                        self.unknown_ty(),
                    );
                    (key_ty, value_ty)
                };

                let lit = if entries.len() <= 256 {
                    Some(Arc::new(DictLiteral {
                        expr: Some(InFile { file, value: expr }),
                        known_keys: known_keys.into_boxed_slice(),
                    }))
                } else {
                    None
                };

                TyKind::Dict(key_ty, value_ty, lit).intern()
            }
            Expr::DictComp { entry, .. } => {
                let key_ty = self.infer_expr(file, entry.key);
                let value_ty = self.infer_expr(file, entry.value);
                TyKind::Dict(key_ty, value_ty, None).intern()
            }
            Expr::Literal { literal } => match literal {
                Literal::Int(x) => TyKind::Int(i64::try_from(*x).ok()).intern(),
                Literal::Float => self.float_ty(),
                Literal::String(s) => TyKind::String(Some(*s)).intern(),
                Literal::Bytes => self.bytes_ty(),
                Literal::Bool(b) => TyKind::Bool(Some(*b)).intern(),
                Literal::None => self.none_ty(),
            },
            Expr::Unary {
                op,
                expr: unary_expr,
            } => op
                .as_ref()
                .map(|op| self.infer_unary_expr(file, expr, *unary_expr, *op))
                .unwrap_or_else(|| self.unknown_ty()),
            Expr::Binary { lhs, rhs, op } => op
                .as_ref()
                .map(|op| self.infer_binary_expr(file, expr, *lhs, *rhs, op.clone()))
                .unwrap_or_else(|| self.unknown_ty()),
            Expr::Dot {
                expr: dot_expr,
                field,
            } => {
                let raw_receiver_ty = self.infer_expr(file, *dot_expr);
                let receiver_ty = raw_receiver_ty.unwrap_optional().unwrap_or(raw_receiver_ty);
                match receiver_ty.kind() {
                    TyKind::Unknown
                    | TyKind::Unbound
                    | TyKind::Any
                    | TyKind::ProviderInstance(Provider::Custom(_)) => self.unknown_ty(),
                    _ => {
                        if field.is_missing() {
                            return self.unknown_ty();
                        }

                        receiver_ty
                            .fields(db)
                            .and_then(|mut fields| {
                                fields.find_map(|(f, ty)| {
                                    if &f.name(db) == field {
                                        Some(ty.clone())
                                    } else {
                                        None
                                    }
                                })
                            })
                            .unwrap_or_else(|| {
                                match receiver_ty.kind() {
                                    TyKind::Struct(Some(Struct::FieldSignature { ty })) => {
                                        return ty.clone()
                                    }
                                    TyKind::Struct(Some(Struct::RuleAttributes {
                                        rule_kind,
                                        attrs,
                                    })) => {
                                        let common = common_attributes_query(db);
                                        let common_attrs = match rule_kind {
                                            RuleKind::Build => common.build(db),
                                            RuleKind::Repository => common.repository(db),
                                        };
                                        return attrs
                                            .attrs
                                            .iter()
                                            .find_map(|(name, attr)| {
                                                if name == field {
                                                    attr.as_ref()
                                                        .map(|attr| attr.resolved_ty(db, rule_kind))
                                                } else {
                                                    None
                                                }
                                            })
                                            .or_else(|| {
                                                common_attrs.iter().find_map(|(name, attr)| {
                                                    (name == field)
                                                        .then(|| attr.resolved_ty(db, rule_kind))
                                                })
                                            })
                                            .unwrap_or_else(|| self.unknown_ty());
                                    }
                                    TyKind::Struct(_) | TyKind::ProviderInstance(_) => {
                                        return self.unknown_ty()
                                    }
                                    _ => {}
                                }

                                self.add_expr_diagnostic_warning_ty(
                                    file,
                                    expr,
                                    format!(
                                        "Cannot access field \"{}\" for type \"{}\"",
                                        field.as_str(),
                                        receiver_ty.display(db).alt()
                                    ),
                                )
                            })
                    }
                }
            }
            Expr::Index { lhs, index } => {
                let raw_lhs_ty = self.infer_expr(file, *lhs);
                let lhs_ty = raw_lhs_ty.unwrap_optional().unwrap_or(raw_lhs_ty);
                let index_ty = self.infer_expr(file, *index);
                let int_ty = self.int_ty();
                let string_ty = self.string_ty();

                // Tuples, Lists, dictionaries, strings, byte literals, and range values, as
                // well as the `Indexable` and `SetIndexable` protocols, support indexing.
                let (target, value, name) = match lhs_ty.kind() {
                    TyKind::Tuple(Tuple::Variable(ty)) => (&int_ty, ty, "tuple"),
                    TyKind::Tuple(Tuple::Simple(tys)) => {
                        let return_ty = match index_ty.kind() {
                            TyKind::Int(Some(x)) => match tys.get(*x as usize) {
                                Some(ty) => ty.clone(),
                                None => self.add_expr_diagnostic_error_ty(
                                    file,
                                    expr,
                                    format!(
                                        "Index {} is out of range for type {}",
                                        x,
                                        lhs_ty.display(db).alt()
                                    ),
                                ),
                            },
                            TyKind::Int(None) => Ty::union(tys.iter().cloned()),
                            _ => self.add_expr_diagnostic_error_ty(
                                file,
                                expr,
                                format!(
                                    "Cannot index tuple with type \"{}\"",
                                    index_ty.display(db).alt()
                                ),
                            ),
                        };

                        return self.set_expr_type(file, expr, return_ty);
                    }
                    TyKind::List(ty) => (&int_ty, ty, "list"),
                    TyKind::Dict(key_ty, value_ty, _) => (key_ty, value_ty, "dict"),
                    TyKind::String(_) => (&int_ty, &string_ty, "string"),
                    TyKind::Bytes => (&int_ty, &int_ty, "bytes"),
                    TyKind::Range => (&int_ty, &int_ty, "range"),
                    kind => {
                        let return_ty = match (kind, index_ty.kind()) {
                            (
                                TyKind::Any | TyKind::Unknown | TyKind::Target,
                                TyKind::Provider(provider),
                            ) => Some(TyKind::ProviderInstance(provider.clone()).intern()),
                            (TyKind::Any | TyKind::Unknown, _) => Some(Ty::unknown()),
                            (TyKind::BuiltinType(ty, _), _) => match ty.indexable_by(db) {
                                Some((expected_index_ty, return_ty)) => {
                                    let expected_index_ty =
                                        resolve_builtin_type_ref(db, &expected_index_ty).0;
                                    let return_ty = resolve_builtin_type_ref(db, &return_ty).0;
                                    if assign_tys(db, &index_ty, &expected_index_ty) {
                                        Some(return_ty)
                                    } else {
                                        None
                                    }
                                }
                                None => None,
                            },
                            _ => None,
                        }
                        .unwrap_or_else(|| {
                            self.add_expr_diagnostic_warning_ty(
                                file,
                                expr,
                                format!("Type \"{}\" is not indexable", lhs_ty.display(db).alt()),
                            )
                        });

                        return self.set_expr_type(file, expr, return_ty);
                    }
                };

                if assign_tys(db, &index_ty, target) {
                    value.clone()
                } else {
                    self.add_expr_diagnostic_warning_ty(
                        file,
                        *lhs,
                        format!(
                            "Cannot index {} with type \"{}\"",
                            name,
                            index_ty.display(db).alt()
                        ),
                    )
                }
            }
            Expr::Call { callee, args } => {
                let mut saw_keyword = false;
                let mut saw_unpacked_dict = false;
                let callee_ty = self.infer_expr(file, *callee);
                let arg_tys: Vec<_> = args
                    .iter()
                    .map(|arg| match arg {
                        Argument::Simple { expr } => {
                            if saw_keyword {
                                self.add_expr_diagnostic_error(
                                    file,
                                    *expr,
                                    String::from(
                                        "Positional argument cannot follow keyword arguments",
                                    ),
                                );
                            }
                            if saw_unpacked_dict {
                                self.add_expr_diagnostic_error(
                                    file,
                                    *expr,
                                    String::from(
                                        "Positional argument cannot follow keyword argument unpacking",
                                    ),
                                );
                            }
                            self.infer_expr(file, *expr)
                        }
                        Argument::Keyword { expr, .. } => {
                            saw_keyword = true;
                            self.infer_expr(file, *expr)
                        }
                        Argument::UnpackedList { expr } => {
                            if saw_keyword {
                                self.add_expr_diagnostic_error(
                                    file,
                                    *expr,
                                    String::from(
                                        "Unpacked iterable argument cannot follow keyword arguments",
                                    ),
                                );
                            }
                            if saw_unpacked_dict {
                                self.add_expr_diagnostic_error(
                                    file,
                                    *expr,
                                    String::from(
                                        "Unpacked iterable argument cannot follow keyword argument unpacking",
                                    ),
                                );
                            }
                            self.infer_expr(file, *expr)
                        }
                        Argument::UnpackedDict { expr } => {
                            saw_unpacked_dict = true;
                            self.infer_expr(file, *expr)
                        },
                    })
                    .collect();
                let args_with_ty = args.iter().zip(arg_tys.iter());

                // TODO(withered-magic): This is hilariously non-DRY, should probably clean this up at some point.
                match callee_ty.kind() {
                    TyKind::Function(def) => {
                        let module = module(db, def.func().file(db));
                        let params = def.func().params(db).iter().copied();
                        let mut slots: Slots = params
                            .clone()
                            .map(|param| module[param].clone())
                            .collect::<Vec<_>>()[..]
                            .into();
                        let errors = slots.assign_args(args, None).0;

                        for error in errors {
                            self.add_expr_diagnostic_error(file, error.expr, error.message);
                        }

                        let mut missing_params = Vec::new();

                        // Validate argument types.
                        for (param, slot) in params.zip(slots.slots) {
                            let hir_param = &module[param];
                            let param_ty =
                                resolve_type_ref_opt(self, hir_param.type_ref(), def.stmt());

                            // TODO(withered-magic): Deduplicate the following logic for
                            // validating providers, as it's currently shared between
                            // the handlers for `Function`s, `IntrinsicFunction`s, and
                            // `BuiltinFunction`s.
                            let mut validate_provider = |provider| match provider {
                                SlotProvider::Missing => {
                                    if !hir_param.is_optional() {
                                        let name = hir_param.name();
                                        if !name.is_missing() {
                                            missing_params.push(name.clone());
                                        }
                                    }
                                }
                                SlotProvider::Single(expr, index) => {
                                    let ty = &arg_tys[index];
                                    if !assign_tys(db, ty, &param_ty) {
                                        self.add_expr_diagnostic_error(file, expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                    }
                                }
                                _ => {}
                            };

                            match slot {
                                Slot::Positional { provider } | Slot::Keyword { provider, .. } => {
                                    validate_provider(provider);
                                }
                                Slot::ArgsList { providers, .. }
                                | Slot::KwargsDict { providers } => {
                                    providers.into_iter().for_each(validate_provider);
                                }
                            }
                        }

                        // Emit diagnostic for missing parameters.
                        if !missing_params.is_empty() {
                            let mut message = String::from("Argument missing for parameter(s) ");
                            for (i, name) in missing_params.into_iter().enumerate() {
                                if i > 0 {
                                    message.push_str(", ");
                                }
                                message.push('"');
                                message.push_str(name.as_str());
                                message.push('"');
                            }

                            self.add_expr_diagnostic_error(file, expr, message);
                        }

                        self.infer_func_ret_ty(def)
                    }
                    TyKind::IntrinsicFunction(func, subst) => {
                        let params = func.params(db);
                        let mut slots: Slots = params[..].into();
                        let errors = slots.assign_args(args, None).0;

                        for error in errors {
                            self.add_expr_diagnostic_error(file, error.expr, error.message);
                        }

                        // Validate argument types.
                        for (param, slot) in params.iter().zip(slots.slots) {
                            let param_ty = match param {
                                IntrinsicFunctionParam::Positional { ty, .. }
                                | IntrinsicFunctionParam::Keyword { ty, .. }
                                | IntrinsicFunctionParam::ArgsList { ty } => ty.clone(),
                                IntrinsicFunctionParam::KwargsDict => self.any_ty(),
                            }
                            .substitute(&subst.args);

                            let mut validate_provider = |provider| match provider {
                                SlotProvider::Missing => {
                                    if !param.is_optional() {
                                        self.add_expr_diagnostic_error(
                                            file,
                                            expr,
                                            format!(
                                                "Missing expected argument of type \"{}\"",
                                                param_ty.display(db).alt()
                                            ),
                                        );
                                    }
                                }
                                SlotProvider::Single(expr, index) => {
                                    let ty = &arg_tys[index];
                                    if !assign_tys(db, ty, &param_ty) {
                                        self.add_expr_diagnostic_error(file, expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                    }
                                    if let IntrinsicFunctionParam::Keyword {
                                        name,
                                        deprecated,
                                        ..
                                    } = param
                                    {
                                        if *deprecated {
                                            let source_map = source_map(self.db, file);
                                            let arg_name_node = source_map
                                                .expr_map_back
                                                .get(&expr)
                                                .and_then(|arg_value_ptr| {
                                                    arg_value_ptr.syntax_node_ptr().try_to_node(
                                                        &parse(self.db, file).syntax(self.db),
                                                    )
                                                })
                                                .and_then(|arg_value_node| arg_value_node.parent())
                                                .and_then(ast::KeywordArgument::cast)
                                                .and_then(|keyword_arg| keyword_arg.name());
                                            if let Some(arg_name_node) = arg_name_node {
                                                self.add_diagnostic_for_range(
                                                    file,
                                                    Severity::Info,
                                                    arg_name_node.syntax().text_range(),
                                                    Some(vec![DiagnosticTag::Deprecated]),
                                                    format!(
                                                        "Argument \"{}\" is deprecated",
                                                        name.as_str()
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            };

                            match slot {
                                Slot::Positional { provider } | Slot::Keyword { provider, .. } => {
                                    validate_provider(provider)
                                }
                                Slot::ArgsList { providers, .. }
                                | Slot::KwargsDict { providers } => {
                                    providers.into_iter().for_each(validate_provider);
                                }
                            }
                        }

                        func.maybe_unique_ret_type(db, args_with_ty)
                            .unwrap_or_else(|| func.ret_ty(db).substitute(&subst.args))
                    }
                    TyKind::BuiltinFunction(func) => {
                        let params = func.params(db);
                        let mut slots: Slots = params[..].into();
                        let errors = slots.assign_args(args, None).0;

                        for error in errors {
                            self.add_expr_diagnostic_error(file, error.expr, error.message);
                        }

                        let mut missing_params = Vec::new();

                        // Validate argument types.
                        for (param, slot) in params.iter().zip(slots.slots) {
                            let param_ty = resolve_type_ref_opt(self, param.type_ref(), None);
                            let mut validate_provider = |provider| match provider {
                                SlotProvider::Missing => {
                                    if param.is_mandatory() {
                                        let name = param.name();
                                        if !name.is_missing() {
                                            missing_params.push(name.clone());
                                        }
                                    }
                                }
                                SlotProvider::Single(expr, index) => {
                                    let ty = &arg_tys[index];
                                    if !assign_tys(db, ty, &param_ty) {
                                        self.add_expr_diagnostic_error(file, expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                    }
                                }
                                _ => {}
                            };

                            match slot {
                                Slot::Positional { provider } | Slot::Keyword { provider, .. } => {
                                    validate_provider(provider)
                                }
                                Slot::ArgsList { providers, .. }
                                | Slot::KwargsDict { providers } => {
                                    providers.into_iter().for_each(validate_provider);
                                }
                            }
                        }

                        // Emit diagnostic for missing parameters.
                        if !missing_params.is_empty() {
                            let mut message = String::from("Argument missing for parameter(s) ");
                            for (i, name) in missing_params.into_iter().enumerate() {
                                if i > 0 {
                                    message.push_str(", ");
                                }
                                message.push('"');
                                message.push_str(name.as_str());
                                message.push('"');
                            }

                            self.add_expr_diagnostic_error(file, expr, message);
                        }

                        func.maybe_unique_ret_type(self, file, expr, args_with_ty)
                            .unwrap_or_else(|| {
                                resolve_type_ref(self, func.ret_type_ref(db), None).0
                            })
                    }
                    TyKind::Rule(rule) => {
                        let mut slots = Slots::from_rule(db, rule);
                        let mut missing_attrs = Vec::new();
                        slots.assign_args(args, None);

                        // Validate argument types.
                        for ((name, attr), slot) in rule.attrs(db).zip(slots.slots) {
                            let expected_ty = attr.expected_ty(db);
                            if let Slot::Keyword { provider, .. } = slot {
                                match provider {
                                    SlotProvider::Single(expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &expected_ty) {
                                            self.add_expr_diagnostic_error(file, expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), expected_ty.display(self.db).alt()));
                                        }
                                    }
                                    SlotProvider::Missing if attr.mandatory => {
                                        missing_attrs.push(name);
                                    }
                                    _ => {}
                                }
                            }
                        }

                        // Emit diagnostic for missing attributes.
                        if !missing_attrs.is_empty() {
                            let mut message = String::from("Argument missing for attribute(s) ");
                            for (i, name) in missing_attrs.iter().enumerate() {
                                if i > 0 {
                                    message.push_str(", ");
                                }
                                message.push('"');
                                message.push_str(name.as_str());
                                message.push('"');
                            }

                            self.add_expr_diagnostic_error(file, expr, message);
                        }

                        self.none_ty()
                    }
                    TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                        TyKind::ProviderInstance(provider.clone()).intern()
                    }
                    TyKind::Tag(tag_class) => {
                        // TODO(withered-magic): Much of this logic is duplicated from handling `TyKind::Rule` above.
                        let mut slots = Slots::from_tag_class(tag_class);
                        slots.assign_args(args, None);

                        let mut missing_attrs = Vec::new();

                        // Validate argument types.
                        for (data, slot) in tag_class
                            .attrs
                            .iter()
                            .flat_map(|attrs| attrs.iter())
                            .zip(slots.slots)
                        {
                            let expected_ty = data.attr.expected_ty(db);
                            if let Slot::Keyword { provider, .. } = slot {
                                match provider {
                                    SlotProvider::Single(expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &expected_ty) {
                                            self.add_expr_diagnostic_error(file, expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), expected_ty.display(self.db).alt()));
                                        }
                                    }
                                    SlotProvider::Missing if data.attr.mandatory => {
                                        missing_attrs.push(&data.name);
                                    }
                                    _ => {}
                                }
                            }
                        }

                        // Emit diagnostic for missing parameters.
                        if !missing_attrs.is_empty() {
                            let mut message = String::from("Argument missing for attribute(s) ");
                            for (i, name) in missing_attrs.iter().enumerate() {
                                if i > 0 {
                                    message.push_str(", ");
                                }
                                message.push('"');
                                message.push_str(name.as_str());
                                message.push('"');
                            }

                            self.add_expr_diagnostic_error(file, expr, message);
                        }

                        self.none_ty()
                    }
                    TyKind::Macro(makro) => {
                        let mut slots = Slots::from_macro(makro);
                        let mut missing_attrs = Vec::new();
                        slots.assign_args(args, None);

                        // Check for any disallowed attributes.
                        for arg in args.iter() {
                            match arg {
                                Argument::Keyword { name, expr }
                                    if makro.disallowed_attrs().any(|n| n == name) =>
                                {
                                    self.add_expr_diagnostic_error(
                                        file,
                                        *expr,
                                        format!("Cannot set attribute \"{}\"", name.as_str()),
                                    );
                                }
                                _ => {}
                            }
                        }

                        // Validate attribute types.
                        for ((name, attr), slot) in makro.attrs().zip(slots.slots) {
                            let expected_ty = attr.expected_ty(db);
                            if let Slot::Keyword { provider, .. } = slot {
                                match provider {
                                    SlotProvider::Single(expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &expected_ty) {
                                            self.add_expr_diagnostic_error(file, expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), expected_ty.display(self.db).alt()));
                                        }
                                    }
                                    SlotProvider::Missing if attr.mandatory => {
                                        missing_attrs.push(name);
                                    }
                                    _ => {}
                                }
                            }
                        }

                        // Emit diagnostic for missing attributes.
                        if !missing_attrs.is_empty() {
                            let mut message = String::from("Argument missing for attribute(s) ");
                            for (i, name) in missing_attrs.iter().enumerate() {
                                if i > 0 {
                                    message.push_str(", ");
                                }
                                message.push('"');
                                message.push_str(name.as_str());
                                message.push('"');
                            }

                            self.add_expr_diagnostic_error(file, expr, message);
                        }

                        self.none_ty()
                    }
                    TyKind::Subrule(subrule) => {
                        if let (Some(mut slots), Some(impl_fn)) =
                            (Slots::from_subrule(db, subrule), &subrule.implementation)
                        {
                            let errors = slots.assign_args(args, None).0;
                            for error in errors {
                                self.add_expr_diagnostic_error(file, error.expr, error.message);
                            }
                            self.infer_func_ret_ty(impl_fn)
                        } else {
                            self.unknown_ty()
                        }
                    }
                    TyKind::Protocol(Protocol::Callable) => self.unknown_ty(),
                    TyKind::Union(tys) if tys.iter().all(|t| is_callable_or_dynamic(t.kind())) => {
                        let ret_tys: Vec<Ty> = tys
                            .iter()
                            .map(|t| match t.kind() {
                                TyKind::Function(def) => self.infer_func_ret_ty(def),
                                TyKind::Subrule(subrule) => subrule
                                    .implementation
                                    .as_ref()
                                    .map(|f| self.infer_func_ret_ty(f))
                                    .unwrap_or_else(|| self.unknown_ty()),
                                _ => t.ret_ty(db).unwrap_or_else(|| self.unknown_ty()),
                            })
                            .collect();
                        Ty::union(ret_tys.into_iter())
                    }
                    TyKind::Unknown | TyKind::Any | TyKind::Unbound => self.unknown_ty(),
                    _ => self.add_expr_diagnostic_warning_ty(
                        file,
                        expr,
                        format!("Type \"{}\" is not callable", callee_ty.display(db).alt()),
                    ),
                }
            }
            Expr::Tuple { exprs } => TyKind::Tuple(Tuple::Simple(
                exprs
                    .iter()
                    .map(|expr| self.infer_expr(file, *expr))
                    .collect(),
            ))
            .intern(),
            Expr::If {
                if_expr,
                test,
                else_expr,
            } => {
                self.infer_expr(file, *test);
                let if_ty = self.infer_expr(file, *if_expr);
                let else_ty = self.infer_expr(file, *else_expr);
                match (if_ty.kind(), else_ty.kind()) {
                    (TyKind::List(t), TyKind::List(u)) if u.is_unknown() && !t.is_unknown() => {
                        Ty::list(t.clone())
                    }
                    (TyKind::List(u), TyKind::List(t)) if u.is_unknown() && !t.is_unknown() => {
                        Ty::list(t.clone())
                    }
                    (TyKind::Dict(k, v, _), TyKind::Dict(uk, uv, _))
                        if uk.is_unknown()
                            && uv.is_unknown()
                            && (!k.is_unknown() || !v.is_unknown()) =>
                    {
                        Ty::dict(k.clone(), v.clone(), None)
                    }
                    (TyKind::Dict(uk, uv, _), TyKind::Dict(k, v, _))
                        if uk.is_unknown()
                            && uv.is_unknown()
                            && (!k.is_unknown() || !v.is_unknown()) =>
                    {
                        Ty::dict(k.clone(), v.clone(), None)
                    }
                    _ => Ty::union([if_ty, else_ty].into_iter()),
                }
            }
            Expr::Slice {
                lhs,
                start,
                end,
                step,
            } => {
                let mut check_slice_component = |expr| {
                    let ty = self.infer_expr(file, expr);
                    if !assign_tys(db, &ty, &self.int_ty()) && !assign_tys(db, &ty, &self.none_ty())
                    {
                        self.add_expr_diagnostic_error(
                            file,
                            expr,
                            "`start`, `stop`, and `step` operands must be integers or `None`",
                        )
                    }
                };

                start.map(&mut check_slice_component);
                end.map(&mut check_slice_component);
                step.map(&mut check_slice_component);

                let lhs_ty = self.infer_expr(file, *lhs);
                match lhs_ty.kind() {
                    TyKind::String(_) => self.string_ty(),
                    TyKind::Bytes => self.bytes_ty(),
                    TyKind::Tuple(Tuple::Simple(tys)) => Ty::union(tys.iter().cloned()),
                    TyKind::Tuple(Tuple::Variable(ty)) => Ty::list(ty.clone()),
                    TyKind::Range => Ty::list(self.int_ty()),
                    TyKind::List(ty) | TyKind::Protocol(Protocol::Sequence(ty)) => {
                        Ty::list(ty.clone())
                    }
                    TyKind::Unknown | TyKind::Any => self.unknown_ty(),
                    _ => self.add_expr_diagnostic_warning_ty(
                        file,
                        expr,
                        format!(
                            "Cannot slice expression of type \"{}\"",
                            lhs_ty.display(db).alt()
                        ),
                    ),
                }
            }
            Expr::Paren { expr } => self.infer_expr(file, *expr),
            Expr::Lambda { func, body } => TyKind::Function(FunctionDef::Lambda {
                func: *func,
                body: InFile { file, value: *body },
            })
            .intern(),
            _ => self.unknown_ty(),
        };
        self.set_expr_type(file, expr, ty)
    }

    fn infer_unary_expr(&mut self, file: File, parent: ExprId, expr: ExprId, op: UnaryOp) -> Ty {
        let ty = self.infer_expr(file, expr);
        match self.check_unary_expr(&ty, op) {
            Ok(ty) => ty,
            Err(()) => self.add_expr_diagnostic_error_ty(
                file,
                parent,
                format!(
                    "Operator \"{}\" is not supported for type \"{}\"",
                    op,
                    ty.display(self.db).alt()
                ),
            ),
        }
    }

    fn check_unary_expr(&self, ty: &Ty, op: UnaryOp) -> Result<Ty, ()> {
        Ok(match (op, ty.kind()) {
            (UnaryOp::Arith(_) | UnaryOp::Inv, TyKind::Int(_)) => self.int_ty(),
            (UnaryOp::Arith(_), TyKind::Float) => self.float_ty(),
            (UnaryOp::Not, _) => self.bool_ty(),
            (_, TyKind::Unknown | TyKind::Any) => self.unknown_ty(),
            (op, TyKind::Union(tys)) => {
                let mut mapped_tys = Vec::with_capacity(tys.len());
                for ty in tys.iter() {
                    mapped_tys.push(self.check_unary_expr(ty, op)?);
                }
                Ty::union(mapped_tys.into_iter())
            }
            _ => return Err(()),
        })
    }

    fn check_binary_op_pair(&self, op: &BinaryOp, lhs: &Ty, rhs: &Ty) -> Option<Ty> {
        let lhs_kind = lhs.kind();
        let rhs_kind = rhs.kind();
        match (lhs_kind, rhs_kind) {
            (TyKind::Any | TyKind::Unknown, _) | (_, TyKind::Any | TyKind::Unknown) => {
                return Some(self.unknown_ty());
            }
            _ => {}
        }
        match op {
            BinaryOp::Arith(op) => match (lhs_kind, rhs_kind, op) {
                (TyKind::String(Some(s1)), TyKind::String(Some(s2)), ArithOp::Add) => {
                    let s1 = &s1.value(self.db);
                    let s2 = &s2.value(self.db);
                    let mut s = String::with_capacity(s1.len() + s2.len());
                    s.push_str(s1);
                    s.push_str(s2);
                    Some(
                        TyKind::String(Some(InternedString::new(self.db, s.into_boxed_str())))
                            .intern(),
                    )
                }
                (TyKind::String(_), TyKind::String(_), ArithOp::Add)
                | (TyKind::String(_), _, ArithOp::Mod) => Some(self.string_ty()),
                (TyKind::Bytes, TyKind::Bytes, ArithOp::Add) => Some(self.bytes_ty()),
                (
                    TyKind::List(ty1)
                    | TyKind::Protocol(Protocol::Sequence(ty1) | Protocol::Iterable(ty1)),
                    TyKind::List(ty2)
                    | TyKind::Protocol(Protocol::Sequence(ty2) | Protocol::Iterable(ty2)),
                    ArithOp::Add,
                ) => {
                    if ty1.is_unknown() && !ty2.is_unknown() {
                        Some(Ty::list(ty2.clone()))
                    } else if ty2.is_unknown() && !ty1.is_unknown() {
                        Some(Ty::list(ty1.clone()))
                    } else {
                        Some(Ty::list(Ty::union([ty1.clone(), ty2.clone()].into_iter())))
                    }
                }
                (TyKind::String(_), TyKind::Int(_), ArithOp::Mul)
                | (TyKind::Int(_), TyKind::String(_), ArithOp::Mul) => Some(self.string_ty()),
                (TyKind::Tuple(Tuple::Simple(tys)), TyKind::Int(_), ArithOp::Mul)
                | (TyKind::Int(_), TyKind::Tuple(Tuple::Simple(tys)), ArithOp::Mul) => {
                    Some(TyKind::Tuple(Tuple::Variable(Ty::union(tys.iter().cloned()))).intern())
                }
                (
                    TyKind::Bytes | TyKind::List(_) | TyKind::Tuple(Tuple::Variable(_)),
                    TyKind::Int(_),
                    ArithOp::Mul,
                ) => Some(lhs.clone()),
                (
                    TyKind::Int(_),
                    TyKind::Bytes | TyKind::List(_) | TyKind::Tuple(Tuple::Variable(_)),
                    ArithOp::Mul,
                ) => Some(rhs.clone()),
                (TyKind::Int(Some(x1)), TyKind::Int(Some(x2)), ArithOp::Add) => {
                    Some(TyKind::Int(Some(x1 + x2)).intern())
                }
                (TyKind::Int(_), TyKind::Int(_), _) => Some(self.int_ty()),
                (TyKind::Float, TyKind::Int(_), _)
                | (TyKind::Int(_), TyKind::Float, _)
                | (TyKind::Float, TyKind::Float, _) => Some(self.float_ty()),
                _ => None,
            },
            BinaryOp::Bitwise(op) => match (lhs_kind, rhs_kind, op) {
                (TyKind::Int(_), TyKind::Int(_), _) => Some(self.int_ty()),
                (
                    TyKind::Dict(lhs_key_ty, lhs_value_ty, lhs_lit),
                    TyKind::Dict(rhs_key_ty, rhs_value_ty, rhs_lit),
                    BitwiseOp::Or,
                ) => {
                    let key_ty = if lhs_key_ty.is_unknown() && !rhs_key_ty.is_unknown() {
                        rhs_key_ty.clone()
                    } else if rhs_key_ty.is_unknown() && !lhs_key_ty.is_unknown() {
                        lhs_key_ty.clone()
                    } else {
                        Ty::union([lhs_key_ty.clone(), rhs_key_ty.clone()].into_iter())
                    };
                    let value_ty = if lhs_value_ty.is_unknown() && !rhs_value_ty.is_unknown() {
                        rhs_value_ty.clone()
                    } else if rhs_value_ty.is_unknown() && !lhs_value_ty.is_unknown() {
                        lhs_value_ty.clone()
                    } else {
                        Ty::union([lhs_value_ty.clone(), rhs_value_ty.clone()].into_iter())
                    };
                    Some(Ty::dict(
                        key_ty,
                        value_ty,
                        merge_dict_literals(lhs_lit, rhs_lit),
                    ))
                }
                _ => None,
            },
            BinaryOp::MemberOp(_) => matches!(
                rhs_kind,
                TyKind::List(_)
                    | TyKind::Tuple(_)
                    | TyKind::Dict(_, _, _)
                    | TyKind::String(_)
                    | TyKind::Bytes
                    | TyKind::Protocol(Protocol::Sequence(_))
                    | TyKind::Target
            )
            .then(|| self.bool_ty()),
            _ => Some(self.bool_ty()),
        }
    }

    fn infer_binary_expr(
        &mut self,
        file: File,
        parent: ExprId,
        lhs: ExprId,
        rhs: ExprId,
        op: BinaryOp,
    ) -> Ty {
        let db = self.db;
        let lhs = self.infer_expr(file, lhs);
        let rhs = self.infer_expr(file, rhs);
        let (lhs_effective, rhs_effective) = match op {
            BinaryOp::Logic(_) => (lhs.clone(), rhs.clone()),
            _ => (
                lhs.unwrap_optional().unwrap_or_else(|| lhs.clone()),
                rhs.unwrap_optional().unwrap_or_else(|| rhs.clone()),
            ),
        };
        let lhs_kind = lhs_effective.kind();
        let rhs_kind = rhs_effective.kind();

        if matches!(op, BinaryOp::Bitwise(BitwiseOp::Or)) {
            match (lhs_kind, rhs_kind) {
                (TyKind::Dict(k, v, Some(lit)), TyKind::Unknown | TyKind::Any)
                | (TyKind::Unknown | TyKind::Any, TyKind::Dict(k, v, Some(lit))) => {
                    return Ty::dict(k.clone(), v.clone(), Some(lit.clone()));
                }
                _ => {}
            }
        }

        if matches!(
            op,
            BinaryOp::Arith(_) | BinaryOp::Bitwise(_) | BinaryOp::MemberOp(_)
        ) && (matches!(lhs_kind, TyKind::Union(_)) || matches!(rhs_kind, TyKind::Union(_)))
        {
            let lhs_variants: SmallVec<[Ty; 2]> = match lhs_kind {
                TyKind::Union(tys) => tys.clone(),
                _ => smallvec![lhs_effective.clone()],
            };
            let rhs_variants: SmallVec<[Ty; 2]> = match rhs_kind {
                TyKind::Union(tys) => tys.clone(),
                _ => smallvec![rhs_effective.clone()],
            };
            let has_dynamic = lhs_variants
                .iter()
                .chain(rhs_variants.iter())
                .any(|t| matches!(t.kind(), TyKind::Any | TyKind::Unknown));
            if lhs_variants.len() * rhs_variants.len() <= 16 {
                let mut results = Vec::with_capacity(lhs_variants.len() * rhs_variants.len());
                let mut any_invalid = false;
                for l in &lhs_variants {
                    for r in &rhs_variants {
                        match self.check_binary_op_pair(&op, l, r) {
                            Some(res) => results.push(res),
                            None => any_invalid = true,
                        }
                    }
                }
                if !any_invalid {
                    return if has_dynamic {
                        self.unknown_ty()
                    } else {
                        Ty::union(results.into_iter())
                    };
                }
                if has_dynamic {
                    return self.unknown_ty();
                }
                self.add_expr_diagnostic_warning(
                    file,
                    parent,
                    None,
                    format!(
                        "Operator \"{}\" not supported for types \"{}\" and \"{}\"",
                        op,
                        lhs_kind.display(db).alt(),
                        rhs_kind.display(db).alt()
                    ),
                );
                return if matches!(op, BinaryOp::MemberOp(_)) {
                    self.bool_ty()
                } else {
                    self.unknown_ty()
                };
            }
        }

        let mut unknown = || {
            self.add_expr_diagnostic_warning_ty(
                file,
                parent,
                format!(
                    "Operator \"{}\" not supported for types \"{}\" and \"{}\"",
                    op,
                    lhs_kind.display(db).alt(),
                    rhs_kind.display(db).alt()
                ),
            )
        };

        match (lhs_kind, rhs_kind) {
            (TyKind::Any | TyKind::Unknown, _) | (_, TyKind::Any | TyKind::Unknown) => {
                return self.unknown_ty()
            }
            _ => {}
        }

        match op {
            BinaryOp::Arith(op) => match (lhs_kind, rhs_kind, op) {
                (TyKind::String(Some(s1)), TyKind::String(Some(s2)), ArithOp::Add) => {
                    let s1 = &s1.value(db);
                    let s2 = &s2.value(db);
                    let mut s = String::with_capacity(s1.len() + s2.len());
                    s.push_str(s1);
                    s.push_str(s2);
                    let interned = InternedString::new(db, s.into_boxed_str());
                    TyKind::String(Some(interned)).intern()
                }
                (TyKind::String(_), TyKind::String(_), ArithOp::Add)
                | (TyKind::String(_), _, ArithOp::Mod) => self.string_ty(), // concatenation, string interpolcation
                (TyKind::Bytes, TyKind::Bytes, ArithOp::Add) => self.bytes_ty(), // concatenation
                (
                    TyKind::List(ty1)
                    | TyKind::Protocol(Protocol::Sequence(ty1) | Protocol::Iterable(ty1)),
                    TyKind::List(ty2)
                    | TyKind::Protocol(Protocol::Sequence(ty2) | Protocol::Iterable(ty2)),
                    ArithOp::Add,
                ) => {
                    if ty1.is_unknown() && !ty2.is_unknown() {
                        Ty::list(ty2.clone())
                    } else if ty2.is_unknown() && !ty1.is_unknown() {
                        Ty::list(ty1.clone())
                    } else {
                        Ty::list(Ty::union([ty1.clone(), ty2.clone()].into_iter()))
                    }
                }
                (TyKind::String(_), TyKind::Int(_), ArithOp::Mul)
                | (TyKind::Int(_), TyKind::String(_), ArithOp::Mul) => self.string_ty(),
                (TyKind::Tuple(Tuple::Simple(tys)), TyKind::Int(_), ArithOp::Mul)
                | (TyKind::Int(_), TyKind::Tuple(Tuple::Simple(tys)), ArithOp::Mul) => {
                    TyKind::Tuple(Tuple::Variable(Ty::union(tys.iter().cloned()))).intern()
                }
                (
                    TyKind::Bytes | TyKind::List(_) | TyKind::Tuple(Tuple::Variable(_)),
                    TyKind::Int(_),
                    ArithOp::Mul,
                ) => lhs,
                (
                    TyKind::Int(_),
                    TyKind::Bytes | TyKind::List(_) | TyKind::Tuple(Tuple::Variable(_)),
                    ArithOp::Mul,
                ) => rhs,
                (TyKind::Int(Some(x1)), TyKind::Int(Some(x2)), ArithOp::Add) => {
                    TyKind::Int(Some(x1 + x2)).intern()
                }
                (TyKind::Int(_), TyKind::Int(_), _) => self.int_ty(),
                (TyKind::Float, TyKind::Int(_), _)
                | (TyKind::Int(_), TyKind::Float, _)
                | (TyKind::Float, TyKind::Float, _) => self.float_ty(),
                _ => unknown(),
            },
            BinaryOp::Bitwise(op) => match (lhs_kind, rhs_kind, op) {
                (TyKind::Int(_), TyKind::Int(_), _) => self.int_ty(),
                (
                    TyKind::Dict(lhs_key_ty, lhs_value_ty, lhs_lit),
                    TyKind::Dict(rhs_key_ty, rhs_value_ty, rhs_lit),
                    BitwiseOp::Or,
                ) => {
                    let key_ty = if lhs_key_ty.is_unknown() && !rhs_key_ty.is_unknown() {
                        rhs_key_ty.clone()
                    } else if rhs_key_ty.is_unknown() && !lhs_key_ty.is_unknown() {
                        lhs_key_ty.clone()
                    } else {
                        Ty::union([lhs_key_ty.clone(), rhs_key_ty.clone()].into_iter())
                    };
                    let value_ty = if lhs_value_ty.is_unknown() && !rhs_value_ty.is_unknown() {
                        rhs_value_ty.clone()
                    } else if rhs_value_ty.is_unknown() && !lhs_value_ty.is_unknown() {
                        lhs_value_ty.clone()
                    } else {
                        Ty::union([lhs_value_ty.clone(), rhs_value_ty.clone()].into_iter())
                    };
                    Ty::dict(key_ty, value_ty, merge_dict_literals(lhs_lit, rhs_lit))
                }
                _ => unknown(),
            },
            BinaryOp::MemberOp(_) => {
                if !matches!(
                    rhs_kind,
                    TyKind::List(_)
                        | TyKind::Tuple(_)
                        | TyKind::Dict(_, _, _)
                        | TyKind::String(_)
                        | TyKind::Bytes
                        | TyKind::Protocol(Protocol::Sequence(_))
                        | TyKind::Target
                ) {
                    self.add_expr_diagnostic_warning(
                        file,
                        parent,
                        None,
                        format!(
                            "Operator \"{}\" not supported for types \"{}\" and \"{}\"",
                            op,
                            lhs_kind.display(db).alt(),
                            rhs_kind.display(db).alt()
                        ),
                    );
                }
                self.bool_ty()
            }
            BinaryOp::Logic(LogicOp::Or) => match (lhs_kind, rhs_kind) {
                // TODO(withered-magic): Strip None from optional types once we implement narrowing.
                (TyKind::Bool(Some(lhs)), TyKind::Bool(Some(rhs))) => {
                    TyKind::Bool(Some(*lhs || *rhs)).intern()
                }
                (TyKind::Bool(Some(false)) | TyKind::Int(Some(0)) | TyKind::None, _) => rhs,
                (TyKind::Tuple(Tuple::Simple(tys)), _) if tys.is_empty() => rhs,
                _ => Ty::union([lhs, rhs].into_iter()),
            },
            BinaryOp::Logic(LogicOp::And) => match (lhs_kind, rhs_kind) {
                (TyKind::Bool(Some(lhs)), TyKind::Bool(Some(rhs))) => {
                    TyKind::Bool(Some(*lhs && *rhs)).intern()
                }
                (TyKind::Bool(Some(false)) | TyKind::Int(Some(0)) | TyKind::None, _) => lhs,
                (TyKind::Tuple(Tuple::Simple(tys)), _) if tys.is_empty() => lhs,
                _ => Ty::union([lhs, rhs].into_iter()),
            },
            _ => self.bool_ty(),
        }
    }

    fn infer_assign(
        &mut self,
        file: File,
        expr: ExprId,
        source: Option<ExprId>,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
    ) -> Ty {
        let cached_ty = self
            .cx
            .type_of_expr
            .get(&FileExprId::new(file, expr))
            .cloned();
        cached_ty.unwrap_or_else(|| {
            source
                .and_then(|source| {
                    self.infer_source_expr_assign(file, source, expected_ty, execution_scope);
                    self.cx
                        .type_of_expr
                        .get(&FileExprId::new(file, expr))
                        .cloned()
                })
                .unwrap_or_else(|| self.unknown_ty())
        })
    }

    fn infer_source_expr_assign(
        &mut self,
        file: File,
        source: ExprId,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
    ) {
        let key = FileExprId::new(file, source);
        if self.cx.source_assign_done.contains(&key) {
            return;
        }
        if !self.cx.source_assign_in_progress.insert(key) {
            return;
        }
        self.infer_source_expr_assign_inner(file, source, expected_ty, execution_scope);
        self.cx.source_assign_in_progress.remove(&key);
        if self.cx.active_params.is_empty() {
            self.cx.source_assign_done.insert(key);
        }
    }

    fn infer_source_expr_assign_inner(
        &mut self,
        file: File,
        source: ExprId,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
    ) {
        // Find the parent assignment node. This can be either an assignment statement (`x = 0`), a `for` statement (`for x in 1, 2, 3`), or
        // a for comp clause in a list/dict comprehension (`[x + 1 for x in [1, 2, 3]]`).
        let db = self.db;
        let source_map = source_map(db, file);
        let source_ptr = match source_map.expr_map_back.get(&source) {
            Some(ptr) => ptr,
            _ => return,
        };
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
                            for error in errors.iter() {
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
                self.assign_expr_source_ty(
                    file,
                    source,
                    *expr,
                    source_ty,
                    expected_ty,
                    execution_scope,
                );
                return;
            }
        }

        // Handle assignments in "for" statements and comphrehensions.
        // e.g. `for x in 1, 2, 3` or `[x*y for x in range(5) for y in range(5)]`
        let targets = ast::ForStmt::cast(parent.clone())
            .and_then(|stmt| stmt.targets())
            .or_else(|| {
                ast::CompClauseFor::cast(parent).and_then(|comp_clause| comp_clause.targets())
            });

        let targets = match targets {
            Some(targets) => targets
                .exprs()
                .map(|expr| source_map.expr_map.get(&AstPtr::new(&expr)).unwrap())
                .copied()
                .collect::<Vec<_>>(),
            None => return,
        };

        let raw_source_ty = source_ty.clone();
        let source_ty = raw_source_ty.unwrap_optional().unwrap_or(raw_source_ty);
        let sub_ty = match source_ty.kind() {
            TyKind::List(ty)
            | TyKind::Tuple(Tuple::Variable(ty))
            | TyKind::Protocol(Protocol::Iterable(ty) | Protocol::Sequence(ty)) => ty.clone(),
            TyKind::Tuple(Tuple::Simple(tys)) => Ty::union(tys.iter().cloned()),
            TyKind::Dict(key_ty, _, _) => key_ty.clone(),
            TyKind::Any => self.any_ty(),
            TyKind::Range => self.int_ty(),
            TyKind::StringElems => self.string_ty(),
            TyKind::BytesElems => self.int_ty(),
            TyKind::Unknown => self.unknown_ty(),
            _ => {
                self.add_expr_diagnostic_warning(
                    file,
                    source,
                    None,
                    format!("Type \"{}\" is not iterable", source_ty.display(db).alt()),
                );
                for expr in targets.iter() {
                    self.assign_expr_unknown_rec(file, *expr, execution_scope);
                }
                return;
            }
        };
        if targets.len() == 1 {
            self.assign_expr_source_ty(file, targets[0], targets[0], sub_ty, None, execution_scope);
        } else {
            self.assign_exprs_source_ty(file, source, &targets, sub_ty, execution_scope);
        }
    }

    pub(crate) fn infer_name(
        &mut self,
        file: File,
        name: &Name,
        usage: impl Into<ScopeHirId>,
    ) -> Option<Ty> {
        let hir_id = usage.into();
        let resolver = Resolver::new_for_hir_execution_scope(self.db, file, hir_id);
        let expr_scope = resolver.scope_for_hir_id(hir_id)?;
        let curr_execution_scope = resolver.execution_scope_for_hir_id(hir_id)?;
        let (def_execution_scope, effective_ty) = match resolver.resolve_name(name) {
            Some((def_execution_scope, defs)) => {
                let mut var_defs = Vec::new();

                // The type of a named expression may already be unambigiously known, e.g. in the case of
                // annotated variable declarations or function definitions. In this case, we always use
                // this known type.
                let mut known_ty = None;
                for def in defs {
                    if def.scope > expr_scope {
                        if def_execution_scope != ExecutionScopeId::Module
                            || name.as_str().starts_with('_')
                        {
                            if let (
                                ScopeHirId::Expr(usage_expr),
                                ScopeDef::Variable(VariableDef {
                                    file: def_file,
                                    expr: def_expr,
                                    ..
                                }),
                            ) = (hir_id, def.def)
                            {
                                if *def_file == file
                                    && usage_expr != *def_expr
                                    && shares_enclosing_for_loop(
                                        self.db, file, usage_expr, *def_expr,
                                    )
                                {
                                    self.cx.definition_is_used.insert(
                                        InFile {
                                            file: *def_file,
                                            value: Either::Left(*def_expr),
                                        },
                                        true,
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    let ty = match def.def {
                        ScopeDef::Variable(VariableDef { file, expr, source }) => {
                            if def_execution_scope != ExecutionScopeId::Module
                                || name.as_str().starts_with('_')
                            {
                                if let ScopeHirId::Expr(usage_expr) = hir_id {
                                    let key = InFile {
                                        file: *file,
                                        value: Either::Left(*expr),
                                    };
                                    if usage_expr != *expr {
                                        self.cx.definition_is_used.insert(key, true);
                                    }
                                }
                            }

                            if self.shared_state.options.use_code_flow_analysis {
                                var_defs.push((file, *expr, *source));
                                continue;
                            } else {
                                self.infer_assign(*file, *expr, *source, None, def_execution_scope)
                            }
                        }
                        ScopeDef::Function(def) => {
                            if let Some(stmt) = def.stmt() {
                                self.cx.definition_is_used.insert(
                                    InFile {
                                        file: stmt.file,
                                        value: Either::Right(stmt.value),
                                    },
                                    true,
                                );
                            }
                            TyKind::Function(def.clone()).intern()
                        }
                        ScopeDef::Parameter(ParameterDef { func, index }) => {
                            self.infer_param(file, func.params(self.db)[*index])
                        }
                        ScopeDef::LoadItem(LoadItemDef { load_item, .. }) => {
                            self.infer_load_item(file, *load_item)
                        }
                        // This should be unreachable.
                        _ => continue,
                    };

                    known_ty.get_or_insert(ty);
                }

                // Determine the effective type of the named expression. The effective type is the union of the types
                // of all the values assigned to the name in question. For example, given:
                //
                // x = 1
                // x = "one"
                //
                // then the effective type of `x` would be `int | string`. This type will be further narrowed by
                // the code-flow analysis done below. NOTE: Even if the type has already been determined from the above
                // logic (i.e. `known_ty` is `Some`), we still compute the effective type if only to infer types
                // for the relevant assignment statements.
                let effective_ty = Ty::union(var_defs.into_iter().map(|(file, expr, source)| {
                    self.infer_assign(*file, expr, source, known_ty.clone(), def_execution_scope)
                }));

                if known_ty.is_some() {
                    return known_ty;
                }

                (def_execution_scope, effective_ty)
            }

            None => {
                return Some(match resolver.resolve_name_in_prelude_or_builtins(name)? {
                    ScopeDef::IntrinsicFunction(func) => {
                        TyKind::IntrinsicFunction(func, Substitution::new_identity(0)).intern()
                    }
                    ScopeDef::BuiltinFunction(func) => TyKind::BuiltinFunction(func).intern(),
                    ScopeDef::BuiltinVariable(type_ref) => {
                        resolve_builtin_type_ref(self.db, &type_ref).0
                    }
                    // Handle symbols declared/loaded in the prelude file.
                    ScopeDef::Variable(def) => self.infer_expr(def.file, def.expr),
                    ScopeDef::Function(def) => TyKind::Function(def.clone()).intern(),
                    ScopeDef::LoadItem(def) => self.infer_load_item(def.file, def.load_item),
                    _ => return None,
                });
            }
        };

        // TODO(withered-magic): We should eventually apply narrowing to the effective type here.
        let start_ty = if def_execution_scope != curr_execution_scope {
            effective_ty.clone()
        } else {
            self.unbound_ty()
        };

        // See if we can narrow the effective type further through code-flow analysis. If not, then
        // fall back to the effective type.
        Some(
            self.infer_name_from_code_flow(file, name, hir_id, curr_execution_scope, &start_ty)
                .unwrap_or(effective_ty),
        )
    }

    fn infer_name_from_code_flow(
        &mut self,
        file: File,
        name: &Name,
        usage: impl Into<ScopeHirId>,
        execution_scope: ExecutionScopeId,
        start_ty: &Ty,
    ) -> Option<Ty> {
        // If an expression is missing its corresponding node in the code flow graph, that
        // means the expression is unreachable. We use the `Never` type to represent this case.
        let cfg = code_flow_graph(self.db, file).cfg(self.db);
        let start_node = match cfg.hir_to_flow_node.get(&usage.into()) {
            Some(start_node) => start_node,
            None => return Some(TyKind::Never.intern()),
        };
        self.infer_ref_from_flow_node(cfg, file, execution_scope, name, start_ty, *start_node)
    }

    /// Returning `None` here means that code-flow analysis failed and that a fallback type should
    /// be returned instead.
    fn infer_ref_from_flow_node(
        &mut self,
        cfg: &CodeFlowGraph,
        file: File,
        execution_scope: ExecutionScopeId,
        name: &Name,
        start_ty: &Ty,
        start_node: FlowNodeId,
    ) -> Option<Ty> {
        if let Some(res) =
            self.read_cached_ref_type_at_flow_node(file, execution_scope, name, start_node)
        {
            return res;
        }

        let mut curr_node_id = start_node;
        let res = 'outer: loop {
            let curr_node = &cfg.flow_nodes[curr_node_id];
            let curr_node_ty = match &curr_node {
                FlowNode::Start => start_ty.clone(),
                FlowNode::Assign {
                    expr,
                    name: node_name,
                    source,
                    antecedent,
                    execution_scope: assign_execution_scope,
                } => {
                    // We need to do the extra check for the execution scope here to handle execution scopes from things
                    // like list/dict comprehensions.
                    if name != node_name || execution_scope != *assign_execution_scope {
                        curr_node_id = *antecedent;
                        continue;
                    }

                    self.infer_source_expr_assign(file, *source, None, execution_scope);
                    self.cx
                        .type_of_expr
                        .get(&FileExprId::new(file, *expr))
                        .cloned()
                        .unwrap_or_else(Ty::never)
                }
                FlowNode::Branch { antecedents } => {
                    let mut antecedent_tys = Vec::with_capacity(antecedents.len());
                    for antecedent in antecedents {
                        match self.infer_ref_from_flow_node(
                            cfg,
                            file,
                            execution_scope,
                            name,
                            start_ty,
                            *antecedent,
                        ) {
                            Some(antecedent_ty) => {
                                antecedent_tys.push(antecedent_ty);
                            }
                            None => break 'outer None,
                        }
                    }
                    Ty::union(antecedent_tys.into_iter())
                }
                FlowNode::Loop { .. } => break 'outer None, // TODO(withered-magic): Correctly handle loops.
                FlowNode::Call { expr, antecedent } => {
                    let ty = self.infer_expr(file, *expr);
                    if matches!(ty.kind(), TyKind::Never) {
                        ty
                    } else {
                        curr_node_id = *antecedent;
                        continue;
                    }
                }
                FlowNode::Unreachable => Ty::never(),
            };

            break Some(curr_node_ty);
        };

        self.cache_ref_type_at_flow_node(file, execution_scope, name, start_node, res)
    }

    fn exists_flow_path(
        &mut self,
        cfg: &CodeFlowGraph,
        file: File,
        from_node: FlowNodeId,
        to_node: FlowNodeId,
    ) -> bool {
        if from_node == to_node {
            true
        } else {
            match &cfg.flow_nodes[from_node] {
                FlowNode::Assign { antecedent, .. } => {
                    self.exists_flow_path(cfg, file, *antecedent, to_node)
                }
                FlowNode::Branch { antecedents } => antecedents
                    .iter()
                    .any(|antecedent| self.exists_flow_path(cfg, file, *antecedent, to_node)),
                FlowNode::Loop { .. } => true,
                FlowNode::Call { expr, antecedent } => {
                    if self.infer_expr(file, *expr) == Ty::never() {
                        false
                    } else {
                        self.exists_flow_path(cfg, file, *antecedent, to_node)
                    }
                }
                _ => false,
            }
        }
    }

    fn read_cached_ref_type_at_flow_node(
        &self,
        file: File,
        execution_scope: ExecutionScopeId,
        name: &Name,
        flow_node: FlowNodeId,
    ) -> Option<Option<Ty>> {
        self.cx
            .flow_node_type_cache
            .get(&CodeFlowCacheKey {
                file,
                execution_scope,
                name: name.clone(),
                flow_node,
            })
            .cloned()
    }

    fn cache_ref_type_at_flow_node(
        &mut self,
        file: File,
        execution_scope: ExecutionScopeId,
        name: &Name,
        flow_node: FlowNodeId,
        res: Option<Ty>,
    ) -> Option<Ty> {
        self.cx.flow_node_type_cache.insert(
            CodeFlowCacheKey {
                file,
                execution_scope,
                name: name.clone(),
                flow_node,
            },
            res.clone(),
        );
        res
    }

    fn assign_expr_source_ty(
        &mut self,
        file: File,
        root: ExprId,
        expr: ExprId,
        source_ty: Ty,
        expected_ty: Option<Ty>,
        execution_scope: ExecutionScopeId,
    ) {
        match module(self.db, file).exprs.get(expr).unwrap() {
            Expr::Name { name } => {
                if execution_scope != ExecutionScopeId::Module || name.as_str().starts_with('_') {
                    self.cx
                        .definition_is_used
                        .entry(InFile {
                            file,
                            value: Either::Left(expr),
                        })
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
                        )
                    }
                    self.set_expr_type(file, expr, expected_ty);
                } else {
                    let is_empty_container = matches!(source_ty.kind(), TyKind::List(e) if e.is_unknown())
                        || matches!(
                            source_ty.kind(),
                            TyKind::Dict(k, v, _) if k.is_unknown() && v.is_unknown()
                        );
                    if is_empty_container {
                        if !self.cx.active_params.is_empty() {
                            return;
                        }
                        let source_ty = self.refine_empty_container_from_mutations(
                            file,
                            expr,
                            name,
                            source_ty,
                            execution_scope,
                        );
                        self.set_expr_type(file, expr, source_ty);
                    } else {
                        self.set_expr_type(file, expr, source_ty);
                    }
                }
            }
            Expr::List { exprs } | Expr::Tuple { exprs } => {
                self.assign_exprs_source_ty(file, root, exprs, source_ty, execution_scope);
            }
            Expr::Paren { expr } => {
                self.assign_expr_source_ty(file, root, *expr, source_ty, None, execution_scope)
            }
            _ => {}
        }
    }

    fn assign_exprs_source_ty(
        &mut self,
        file: File,
        root: ExprId,
        exprs: &[ExprId],
        source_ty: Ty,
        execution_scope: ExecutionScopeId,
    ) {
        match source_ty.kind() {
            TyKind::List(ty) | TyKind::Tuple(Tuple::Variable(ty)) => {
                for expr in exprs.iter().copied() {
                    self.assign_expr_source_ty(file, root, expr, ty.clone(), None, execution_scope);
                }
            }
            TyKind::Tuple(Tuple::Simple(tys)) => {
                let pairs = exprs.iter().copied().zip(tys.iter());
                for (expr, ty) in pairs {
                    self.assign_expr_source_ty(file, root, expr, ty.clone(), None, execution_scope);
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
            TyKind::Any | TyKind::Unknown => {
                for expr in exprs.iter().copied() {
                    self.assign_expr_source_ty(
                        file,
                        root,
                        expr,
                        self.unknown_ty(),
                        None,
                        execution_scope,
                    );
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
                for expr in exprs.iter() {
                    self.assign_expr_unknown_rec(file, *expr, execution_scope);
                }
            }
        }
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
                    .definition_is_used
                    .entry(InFile {
                        file,
                        value: Either::Left(expr),
                    })
                    .or_insert(false);
            }
            _ => node.walk_child_exprs(|expr| {
                self.assign_expr_unknown_rec(file, expr, execution_scope);
            }),
        }
    }

    fn set_expr_type(&mut self, file: File, expr: ExprId, ty: Ty) -> Ty {
        if self.cx.active_params.is_empty() || !ty.is_unknown() {
            self.cx
                .type_of_expr
                .insert(FileExprId::new(file, expr), ty.clone());
        }
        ty
    }

    fn refine_empty_container_from_mutations(
        &mut self,
        file: File,
        expr: ExprId,
        name: &Name,
        source_ty: Ty,
        execution_scope: ExecutionScopeId,
    ) -> Ty {
        let key = FileExprId::new(file, expr);
        if !self.cx.active_container_refinements.insert(key) {
            return source_ty;
        }
        // Temporarily cache the empty container type so self-referential mutations
        // (e.g. `xs.append(xs[0])`) read `list[Unknown]` instead of looping.
        self.cx.type_of_expr.insert(key, source_ty.clone());

        let mod_info = module(self.db, file);
        let stmts: &[StmtId] = match execution_scope {
            ExecutionScopeId::Module => &mod_info.top_level,
            ExecutionScopeId::Def(def_stmt) => match &mod_info[def_stmt] {
                Stmt::Def { stmts, .. } => stmts,
                _ => {
                    self.cx.active_container_refinements.remove(&key);
                    return source_ty;
                }
            },
            ExecutionScopeId::Comp(_) | ExecutionScopeId::Lambda(_) => {
                self.cx.active_container_refinements.remove(&key);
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

    #[allow(clippy::too_many_arguments)]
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
                                for arg in args.iter() {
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
                    } else if matches!(op, Some(AssignOp::Normal)) {
                        if let Expr::Index { lhs: recv, index } = &mod_info[*lhs] {
                            if is_name_expr(mod_info, *recv, name) {
                                dict_keys.push(self.infer_expr(file, *index).widen());
                                dict_vals.push(self.infer_expr(file, *rhs).widen());
                            }
                        }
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

    fn get_common_type(
        &mut self,
        file: File,
        mut exprs: impl Iterator<Item = ExprId>,
        default: Ty,
    ) -> Ty {
        let first = exprs.next();
        first
            .map(|first| self.infer_expr(file, first))
            .and_then(|first_ty| {
                let first_ty = first_ty.normalize();
                exprs
                    .map(|expr| self.infer_expr(file, expr))
                    .all(|ty| Ty::eq(&ty.normalize(), &first_ty))
                    .then_some(first_ty)
            })
            .unwrap_or(default)
    }

    fn add_expr_diagnostic_warning<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        self.add_expr_diagnostic_with_severity(file, expr, Severity::Warning, tags, message)
    }

    fn add_expr_diagnostic_error<T: Into<String>>(&mut self, file: File, expr: ExprId, message: T) {
        self.add_expr_diagnostic_with_severity(file, expr, Severity::Error, None, message)
    }

    fn add_expr_diagnostic_with_severity<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        severity: Severity,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        let range = match source_map(self.db, file).expr_map_back.get(&expr) {
            Some(ptr) => ptr.syntax_node_ptr().text_range(),
            None => return,
        };
        self.add_diagnostic_for_range(file, severity, range, tags, message);
    }

    fn add_expr_diagnostic_error_ty<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        message: T,
    ) -> Ty {
        self.add_expr_diagnostic_error(file, expr, message);
        self.unknown_ty()
    }

    fn add_expr_diagnostic_warning_ty<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        message: T,
    ) -> Ty {
        self.add_expr_diagnostic_warning(file, expr, None, message);
        self.unknown_ty()
    }

    fn add_diagnostic_for_range<T: Into<String>>(
        &mut self,
        file: File,
        severity: Severity,
        range: TextRange,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        self.cx.diagnostics.push(Diagnostic {
            message: message.into(),
            severity,
            range: FileRange {
                file_id: file.id(self.db),
                range,
            },
            tags,
        });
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
                if let Some(ty) = self.cx.func_ret_ty.get(stmt) {
                    return ty.clone();
                }
                if !self.cx.active_func_ret_ty.insert(*stmt) {
                    return self.unknown_ty();
                }

                let file = stmt.file;
                let module = module(self.db, file);
                let mut return_tys = Vec::new();
                let mut has_bare_return = false;
                let mut definitely_terminates = false;

                if let Stmt::Def { stmts, .. } = &module[stmt.value] {
                    self.collect_return_tys(
                        file,
                        module,
                        stmts,
                        &mut return_tys,
                        &mut has_bare_return,
                    );
                    definitely_terminates = self.stmts_definitely_terminate(file, module, stmts);
                }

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
                    self.cx.func_ret_ty.insert(*stmt, ty.clone());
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

    fn stmts_definitely_terminate(
        &mut self,
        file: File,
        module: &crate::def::Module,
        stmts: &[StmtId],
    ) -> bool {
        for stmt_id in stmts {
            match &module[*stmt_id] {
                Stmt::Return { .. } => return true,
                Stmt::Expr { expr } if matches!(module[*expr], Expr::Call { .. }) => {
                    if matches!(self.infer_expr(file, *expr).kind(), TyKind::Never) {
                        return true;
                    }
                }
                Stmt::If {
                    if_stmts,
                    elif_or_else_stmts: Some(else_branch),
                    ..
                } => {
                    let if_term = self.stmts_definitely_terminate(file, module, if_stmts);
                    let else_term = match else_branch {
                        Either::Left(elif_stmt) => {
                            self.stmts_definitely_terminate(file, module, &[*elif_stmt])
                        }
                        Either::Right(else_stmts) => {
                            self.stmts_definitely_terminate(file, module, else_stmts)
                        }
                    };
                    if if_term && else_term {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    pub(crate) fn infer_param(&mut self, file: File, param: ParamId) -> Ty {
        let key = FileParamId::new(file, param);
        if let Some(ty) = self.cx.type_of_param.get(&key) {
            return ty.clone();
        }
        if self.cx.active_params.contains(&key) {
            return self.unknown_ty();
        }
        let nested = !self.cx.active_params.is_empty();

        let ty = {
            let module = module(self.db, file);
            let usage = module.param_to_def_stmt.get(&param).map(|(stmt, _)| *stmt);
            let param_idx = module.param_to_def_stmt.get(&param).map(|(_, idx)| *idx);
            let has_explicit_type_ref = module[param].type_ref().is_some();

            if !has_explicit_type_ref && self.shared_state.options.infer_ctx_attributes {
                if let Some(ty) = self.infer_param_from_rule_usage(file, param) {
                    if !nested {
                        self.cx.type_of_param.insert(key, ty.clone());
                    }
                    return ty;
                }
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
                        if !nested {
                            self.cx.type_of_param.insert(key, ty.clone());
                        }
                        return ty;
                    }

                    let param_name = name.clone();
                    let default_expr = *default;
                    let doc_type_ref = doc_type_ref.clone();
                    let def_stmt = usage;

                    self.cx.active_params.insert(key);
                    let stardoc_ty = silent_doc_ty(self, &doc_type_ref);
                    let mut default_ty = None;
                    let mut has_none_default = false;
                    if let Some(expr) = default_expr {
                        if !self.expr_references_active_param(file, module, expr) {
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
                    }

                    let mut body_tys = Vec::new();
                    if stardoc_ty.is_none() && !param_name.is_missing() {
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
                        } else if let Some(lambda_id) = module.param_to_lambda_expr.get(&param) {
                            if let Expr::Lambda { body, .. } = &module[*lambda_id] {
                                self.collect_param_usage_tys_expr(
                                    file,
                                    module,
                                    &param_name,
                                    *body,
                                    &mut body_tys,
                                );
                            }
                        }
                    }

                    let inner_ty = merge_inferred_param_ty(
                        self.db,
                        stardoc_ty.clone(),
                        default_ty,
                        has_none_default,
                        body_tys,
                    );

                    let final_ty = if stardoc_ty.is_none()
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
                    TyKind::Tuple(Tuple::Variable(inner)).intern()
                }
                Param::KwargsDict {
                    type_ref,
                    doc_type_ref,
                    ..
                } => {
                    let inner = type_ref
                        .as_ref()
                        .map(|type_ref| self.lower_param_type_ref(file, param, type_ref, usage))
                        .or_else(|| silent_doc_ty(self, doc_type_ref))
                        .unwrap_or_else(|| self.unknown_ty());
                    TyKind::Dict(self.string_ty(), inner, None).intern()
                }
            }
        };

        if !nested {
            self.cx.type_of_param.insert(key, ty.clone());
        }
        ty
    }

    fn expr_references_active_param(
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
                };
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

    fn collect_param_usage_tys(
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
                    if let Expr::Name { name } = &module[*lhs] {
                        if name == param_name {
                            match op {
                                Some(AssignOp::Arith(ArithAssignOp::Add)) => {
                                    if !self.expr_references_active_param(file, module, *rhs) {
                                        let rhs_ty = self.infer_expr(file, *rhs);
                                        if let Some(ty) =
                                            infer_param_from_add_operand(rhs_ty.kind())
                                        {
                                            out.push(ty);
                                        }
                                    }
                                }
                                Some(AssignOp::Normal)
                                    if has_none_default
                                        && !self
                                            .expr_references_active_param(file, module, *rhs) =>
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
                {
                    if matches!(&module[*receiver], Expr::Name { name } if name == param_name) {
                        if let Some(ty) =
                            self.infer_param_from_method_call(file, module, field.as_str(), args)
                        {
                            out.push(ty);
                        }
                    }
                }

                // Argument forwarding to typed callables (walking down compound expressions).
                let mut pos_idx = 0usize;
                let mut forwarded: Vec<(ParamArgKey<'_>, ExprId)> = Vec::new();
                let mut can_forward = true;
                for arg in args.iter() {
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
                for arg in args.iter() {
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
                    if let Some(ctx_name) = ctx_name {
                        if let Some(ty) = builtin_types(self.db, file.dialect(self.db))
                            .types(self.db)
                            .get(ctx_name)
                            .cloned()
                        {
                            out.push(ty);
                        }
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
                for clause in comp_clauses.iter() {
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
                for clause in comp_clauses.iter() {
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

    fn infer_param_from_method_call(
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

    fn expected_param_ty_for_call(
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
                let ParamArgKey::Keyword(_) = arg_key else {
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
                    let mut inner_callees = Vec::new();
                    collect_kwargs_forwarding_callees(
                        callee_mod,
                        stmts,
                        &kw_name,
                        &mut inner_callees,
                    );
                    for inner_callee in inner_callees {
                        let inner_ty = self.infer_expr(callee_file, inner_callee);
                        if let Some(ty) = self.expected_param_ty_for_call(
                            &inner_ty,
                            arg_key,
                            depth + 1,
                            visited_stmts,
                        ) {
                            if !ty.is_unknown() && !ty.is_any() {
                                return Some(ty);
                            }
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

    #[allow(clippy::too_many_arguments)]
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

    #[allow(clippy::too_many_arguments)]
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
        if let Expr::Call { callee, args } = &module[expr] {
            if let Expr::Name { name } = &module[*callee] {
                if name == target_name {
                    let resolver = Resolver::new_for_hir_execution_scope(
                        self.db,
                        file,
                        ScopeHirId::Expr(*callee),
                    );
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
                        for arg in args.iter() {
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
        let (name, num_params) = match module[stmt_id] {
            Stmt::Def { func, .. } => (func.name(self.db), func.params(self.db).len()),
            _ => return None,
        };
        let param_name = match &module[param] {
            crate::def::Param::Simple { name, .. } => Some(name.clone()),
            _ => None,
        };
        let call_expr_id = *module.call_expr_with_impl_fn.get(&name)?;
        if let Expr::Call { callee, .. } = &module[call_expr_id] {
            if matches!(&module[*callee], Expr::Name { name } if name.as_str() == "transition") {
                return match param_idx {
                    0 => Some(Ty::dict(self.string_ty(), self.any_ty(), None)),
                    1 => Some(TyKind::Struct(None).intern()),
                    _ => None,
                };
            }
        }
        let callee_ty = self.infer_expr(file, call_expr_id);
        match callee_ty.kind() {
            TyKind::Rule(rule) if num_params == 1 && param_idx == 0 => {
                let ty = builtin_types(self.db, file.dialect(self.db))
                    .types(self.db)
                    .get(match rule.kind {
                        RuleKind::Build => "ctx",
                        RuleKind::Repository => "repository_ctx",
                    })?;
                match (ty.kind(), &rule.attrs) {
                    (TyKind::BuiltinType(ty, _), Some(attrs)) => Some(
                        TyKind::BuiltinType(
                            *ty,
                            Some(TyData::Attributes(rule.kind.clone(), attrs.clone())),
                        )
                        .intern(),
                    ),
                    _ => Some(ty.clone()),
                }
            }
            TyKind::Aspect(aspect) => match param_idx {
                0 => Some(Ty::target()),
                1 => {
                    let ty = builtin_types(self.db, file.dialect(self.db))
                        .types(self.db)
                        .get("ctx")?;
                    match (ty.kind(), &aspect.attrs) {
                        (TyKind::BuiltinType(ty, _), Some(attrs)) => Some(
                            TyKind::BuiltinType(
                                *ty,
                                Some(TyData::Attributes(RuleKind::Build, attrs.clone())),
                            )
                            .intern(),
                        ),
                        _ => Some(ty.clone()),
                    }
                }
                _ => None,
            },
            TyKind::ModuleExtension(_) if param_idx == 0 => {
                builtin_types(self.db, file.dialect(self.db))
                    .types(self.db)
                    .get("module_ctx")
                    .cloned()
            }
            TyKind::Subrule(subrule) => {
                if param_idx == 0 {
                    builtin_types(self.db, file.dialect(self.db))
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
                    1 => Some(TyKind::Struct(None).intern()),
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

    pub fn infer_load_item(&mut self, file: File, load_item: LoadItemId) -> Ty {
        if let Some(ty) = self
            .cx
            .type_of_load_item
            .get(&FileLoadItemId::new(file, load_item))
        {
            return ty.clone();
        }

        let db = self.db;
        let range = || {
            let ptr = source_map(db, file)
                .load_item_map_back
                .get(&load_item)
                .unwrap();
            ptr.syntax_node_ptr().text_range()
        };

        let ty = match &module(db, file).load_items[load_item] {
            LoadItem::Direct { name, load_stmt }
            | LoadItem::Aliased {
                name, load_stmt, ..
            } => {
                self.resolve_load_stmt(file, *load_stmt)
                    .map(|loaded_file| {
                        // Check for potential circular imports, including importing the current file.
                        if file == loaded_file {
                            self.add_diagnostic_for_range(
                                file,
                                Severity::Warning,
                                range(),
                                None,
                                "Cannot load the current file",
                            );
                            return self.unknown_ty();
                        }

                        if self
                            .cx
                            .load_resolution_stack
                            .iter()
                            .any(|(entry_file, _)| loaded_file == *entry_file)
                        {
                            let mut message = String::from("Detected circular import\n");
                            for (_, load_stmt) in self.cx.load_resolution_stack.iter() {
                                message.push_str("- ");
                                message.push_str(load_stmt.module(db));
                                message.push('\n');
                            }
                            message.push_str("- ");
                            message.push_str(load_stmt.module(db));
                            message.push('\n');

                            // Use a range here to avoid having to allocate.
                            for i in 0..self.cx.load_resolution_stack.len() {
                                let (file, load_stmt) = self.cx.load_resolution_stack[i];
                                self.add_diagnostic_for_range(
                                    file,
                                    Severity::Warning,
                                    load_stmt.ptr(db).text_range(),
                                    None,
                                    message.clone(),
                                )
                            }

                            // Also add the current (importing) file.
                            self.add_diagnostic_for_range(
                                file,
                                Severity::Warning,
                                load_stmt.ptr(db).text_range(),
                                None,
                                message,
                            );

                            return self.unknown_ty();
                        }

                        // Add the current file to the load resolution stack.
                        self.push_load_resolution(file, *load_stmt, |tcx| {
                            // TODO(withered-magic): This is potentially super slow.
                            // tcx.infer_all_load_items(loaded_file);

                            match Resolver::resolve_export_in_file(
                                db,
                                loaded_file,
                                &Name::from_str(name),
                            ) {
                                Some(Export::Variable(expr)) => {
                                    tcx.infer_expr(loaded_file, expr.expr)
                                }
                                Some(Export::Function(def)) => TyKind::Function(def).intern(),
                                Some(Export::LoadItem(item)) => {
                                    tcx.infer_load_item(loaded_file, item.load_item)
                                }
                                None => {
                                    tcx.add_diagnostic_for_range(
                                        file,
                                        Severity::Warning,
                                        range(),
                                        None,
                                        format!(
                                            "Could not resolve symbol \"{}\" in module \"{}\"",
                                            name,
                                            load_stmt.module(db)
                                        ),
                                    );
                                    tcx.unknown_ty()
                                }
                            }
                        })
                    })
                    .unwrap_or_else(|| self.unknown_ty())
            }
        };

        self.cx
            .type_of_load_item
            .insert(FileLoadItemId::new(file, load_item), ty.clone());
        ty
    }

    pub fn resolve_load_stmt(&mut self, file: File, load_stmt: LoadStmt) -> Option<File> {
        let id = FileLoadStmt::new(file, load_stmt);

        if let Some(loaded_file) = self.cx.resolved_load_stmts.get(&id) {
            return *loaded_file;
        }

        let module = load_stmt.module(self.db);
        let res = match self
            .db
            .load_file(module, file.dialect(self.db), file.id(self.db))
        {
            Ok(Some(loaded_file)) => Some(loaded_file),
            Ok(None) => return None,
            Err(err) => {
                self.add_diagnostic_for_range(
                    file,
                    Severity::Warning,
                    load_stmt.ptr(self.db).text_range(),
                    None,
                    format!(
                        "Could not resolve module \"{}\": {}",
                        load_stmt.module(self.db),
                        err
                    ),
                );
                None
            }
        };

        self.cx.resolved_load_stmts.insert(id, res);
        res
    }

    fn push_load_resolution<F, T>(&mut self, file: File, load_stmt: LoadStmt, f: F) -> T
    where
        F: FnOnce(&mut Self) -> T,
    {
        self.cx.load_resolution_stack.push((file, load_stmt));
        let res = f(self);
        self.cx.load_resolution_stack.pop();
        res
    }

    pub(crate) fn resolve_call_expr_active_param(
        &mut self,
        file: File,
        expr: ExprId,
        active_arg: usize,
    ) -> Option<usize> {
        let db = self.db;
        match &module(db, file)[expr] {
            Expr::Call { callee, args } => {
                // Determine args that are in invalid positions.
                let mut saw_keyword = false;
                let mut saw_unpacked_dict = false;
                for (index, arg) in args.iter().enumerate() {
                    match arg {
                        Argument::Simple { .. } | Argument::UnpackedList { .. } => {
                            if saw_keyword || saw_unpacked_dict && index == active_arg {
                                return None;
                            }
                        }
                        Argument::Keyword { .. } => saw_keyword = true,
                        Argument::UnpackedDict { .. } => saw_unpacked_dict = true,
                    }
                }

                if active_arg == args.len() && (saw_keyword || saw_unpacked_dict) {
                    return None;
                }

                let callee_ty = self.infer_expr(file, *callee);
                let mut slots: Slots = match callee_ty.kind() {
                    TyKind::Function(def) => {
                        let module = module(db, def.func().file(db));
                        let params = def.func().params(db).iter().copied();
                        params
                            .clone()
                            .map(|param| module[param].clone())
                            .collect::<Vec<_>>()[..]
                            .into()
                    }
                    TyKind::IntrinsicFunction(func, _) => func.params(db)[..].into(),
                    TyKind::BuiltinFunction(func) => func.params(db)[..].into(),
                    TyKind::Rule(rule) => Slots::from_rule(db, rule),
                    TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                        Slots::from_provider(db, provider)
                    }
                    TyKind::Tag(tag_class) => Slots::from_tag_class(tag_class),
                    TyKind::Macro(makro) => Slots::from_macro(makro),
                    TyKind::Subrule(subrule) => Slots::from_subrule(db, subrule)?,
                    _ => return None,
                };

                slots.assign_args(args, Some(active_arg)).1
            }
            _ => None,
        }
    }

    fn types(&self) -> &IntrinsicTypes {
        self.intrinsics.types(self.db)
    }

    fn any_ty(&self) -> Ty {
        self.types().any.clone()
    }

    fn unbound_ty(&self) -> Ty {
        self.types().unbound.clone()
    }

    fn unknown_ty(&self) -> Ty {
        self.types().unknown.clone()
    }

    fn none_ty(&self) -> Ty {
        self.types().none.clone()
    }

    fn bool_ty(&self) -> Ty {
        self.types().bool.clone()
    }

    fn int_ty(&self) -> Ty {
        self.types().int.clone()
    }

    fn float_ty(&self) -> Ty {
        self.types().float.clone()
    }

    fn string_ty(&self) -> Ty {
        self.types().string.clone()
    }

    fn bytes_ty(&self) -> Ty {
        self.types().bytes.clone()
    }
}

#[derive(Clone, Copy)]
enum ParamArgKey<'a> {
    Positional(usize),
    Keyword(&'a Name),
}

fn is_name_expr(module: &crate::def::Module, expr: ExprId, target: &Name) -> bool {
    matches!(&module[expr], Expr::Name { name } if name == target)
}

fn merge_dict_literals(
    lhs: &Option<Arc<DictLiteral>>,
    rhs: &Option<Arc<DictLiteral>>,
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
        for (k, v) in lhs.known_keys.iter() {
            insert_or_replace(*k, v.clone());
        }
    }
    if let Some(rhs) = rhs {
        for (k, v) in rhs.known_keys.iter() {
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
            {
                if let Argument::Simple { expr } = &args[0] {
                    return expr_contains_param_name(module, *expr, target);
                }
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
                for elem_expr in exprs.iter() {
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
            {
                if let Argument::Simple { expr } = &args[0] {
                    return is_alias_rhs(module, *expr, target);
                }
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
                if let Expr::Name { name: alias } = &module[*lhs] {
                    if alias != target
                        && !param_names.contains(alias)
                        && is_alias_rhs(module, *rhs, target)
                    {
                        out.push(alias.clone());
                    }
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

fn infer_param_from_add_operand(other: &TyKind) -> Option<Ty> {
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

fn infer_param_from_binary_op(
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

fn collect_kwargs_forwarding_callees(
    module: &crate::def::Module,
    stmts: &[StmtId],
    kw_name: &Name,
    out: &mut Vec<ExprId>,
) {
    for stmt_id in stmts {
        match &module[*stmt_id] {
            Stmt::Expr { expr } | Stmt::Return { expr: Some(expr) } => {
                collect_kwargs_forwarding_callees_expr(module, *expr, kw_name, out);
            }
            Stmt::Assign { rhs, .. } => {
                collect_kwargs_forwarding_callees_expr(module, *rhs, kw_name, out);
            }
            Stmt::If {
                test,
                if_stmts,
                elif_or_else_stmts,
            } => {
                collect_kwargs_forwarding_callees_expr(module, *test, kw_name, out);
                collect_kwargs_forwarding_callees(module, if_stmts, kw_name, out);
                match elif_or_else_stmts {
                    Some(Either::Left(elif_stmt)) => {
                        collect_kwargs_forwarding_callees(module, &[*elif_stmt], kw_name, out);
                    }
                    Some(Either::Right(else_stmts)) => {
                        collect_kwargs_forwarding_callees(module, else_stmts, kw_name, out);
                    }
                    None => {}
                }
            }
            Stmt::For {
                iterable, stmts, ..
            } => {
                collect_kwargs_forwarding_callees_expr(module, *iterable, kw_name, out);
                collect_kwargs_forwarding_callees(module, stmts, kw_name, out);
            }
            _ => {}
        }
    }
}

fn collect_kwargs_forwarding_callees_expr(
    module: &crate::def::Module,
    expr: ExprId,
    kw_name: &Name,
    out: &mut Vec<ExprId>,
) {
    if let Expr::Call { callee, args } = &module[expr] {
        let forwards_kw = args
            .iter()
            .any(|arg| matches!(arg, Argument::UnpackedDict { expr } if is_name_expr(module, *expr, kw_name)));
        if forwards_kw {
            out.push(*callee);
        }
        collect_kwargs_forwarding_callees_expr(module, *callee, kw_name, out);
        for arg in args.iter() {
            let arg_expr = match arg {
                Argument::Simple { expr }
                | Argument::Keyword { expr, .. }
                | Argument::UnpackedList { expr }
                | Argument::UnpackedDict { expr } => *expr,
            };
            collect_kwargs_forwarding_callees_expr(module, arg_expr, kw_name, out);
        }
    } else if !matches!(&module[expr], Expr::Lambda { .. }) {
        module[expr].walk_child_exprs(|child| {
            collect_kwargs_forwarding_callees_expr(module, child, kw_name, out);
        });
    }
}

fn is_concrete_ty(ty: &Ty) -> bool {
    !ty.is_unknown() && !ty.is_any()
}

fn merge_inferred_param_ty(
    _db: &dyn crate::Db,
    stardoc_ty: Option<Ty>,
    default_ty: Option<Ty>,
    has_none_default: bool,
    body_tys: Vec<Ty>,
) -> Ty {
    if let Some(ty) = stardoc_ty {
        let ty = ty.widen();
        return if has_none_default {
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
        } else {
            ty
        };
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
            TyKind::List(elem) if !is_concrete_ty(elem) && has_concrete_list => continue,
            TyKind::Depset(elem) if !is_concrete_ty(elem) && has_concrete_depset => continue,
            TyKind::Dict(k, v, _)
                if !is_concrete_ty(k) && !is_concrete_ty(v) && has_concrete_dict =>
            {
                continue;
            }
            TyKind::Dict(k, v, _)
                if !is_concrete_ty(v)
                    && candidates.iter().any(|other| {
                        matches!(
                            other.kind(),
                            TyKind::Dict(ok, ov, _) if ok == k && is_concrete_ty(ov)
                        )
                    }) =>
            {
                continue;
            }
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if !is_concrete_ty(elem) && has_concrete_iterable =>
            {
                continue;
            }
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if candidates
                    .iter()
                    .any(|other| matches!(other.kind(), TyKind::List(le) if le == elem)) =>
            {
                continue;
            }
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

fn needs_outer_fallback(db: &dyn crate::Db, ty: &Ty) -> bool {
    if ty.is_unknown() {
        return true;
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
        (TyKind::Depset(ie), TyKind::Depset(oe)) if ie.is_unknown() && is_concrete_ty(oe) => {
            attach_none_if_needed(Ty::depset(oe.clone()), nullable)
        }
        (TyKind::Dict(ik, iv, _), TyKind::Dict(ok, ov, _))
            if (ik.is_unknown() || iv.is_unknown())
                && (is_concrete_ty(ok) || is_concrete_ty(ov)) =>
        {
            let k = if ik.is_unknown() { ok } else { ik };
            let v = if iv.is_unknown() { ov } else { iv };
            attach_none_if_needed(Ty::dict(k.clone(), v.clone(), None), nullable)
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

fn is_callable_or_dynamic(kind: &TyKind) -> bool {
    matches!(
        kind,
        TyKind::Function(_)
            | TyKind::BuiltinFunction(_)
            | TyKind::IntrinsicFunction(_, _)
            | TyKind::Rule(_)
            | TyKind::Macro(_)
            | TyKind::Provider(_)
            | TyKind::ProviderRawConstructor(_, _)
            | TyKind::Tag(_)
            | TyKind::Subrule(_)
            | TyKind::Protocol(Protocol::Callable)
            | TyKind::Unknown
            | TyKind::Any
            | TyKind::Unbound
            | TyKind::Never
    )
}

fn shares_enclosing_for_loop(
    db: &dyn crate::Db,
    file: File,
    usage_expr: ExprId,
    def_expr: ExprId,
) -> bool {
    let sm = source_map(db, file);
    let (Some(usage_ptr), Some(def_ptr)) = (
        sm.expr_map_back.get(&usage_expr),
        sm.expr_map_back.get(&def_expr),
    ) else {
        return false;
    };
    let root = parse(db, file).syntax(db);
    let Some(usage_node) = usage_ptr.try_to_node(&root) else {
        return false;
    };
    let def_range = def_ptr.syntax_node_ptr().text_range();
    usage_node
        .syntax()
        .ancestors()
        .filter_map(ast::ForStmt::cast)
        .any(|for_stmt| for_stmt.syntax().text_range().contains_range(def_range))
}
