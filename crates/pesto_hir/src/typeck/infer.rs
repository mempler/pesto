use std::sync::Arc;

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
use pesto_syntax::ast::ArithAssignOp;
use pesto_syntax::ast::ArithOp;
use pesto_syntax::ast::AssignOp;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstPtr;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::BitwiseOp;
use pesto_syntax::ast::CmpOp;
use pesto_syntax::ast::LogicOp;
use pesto_syntax::ast::MemberOp;
use pesto_syntax::ast::SyntaxNodePtr;
use pesto_syntax::ast::UnaryOp;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use smallvec::smallvec;

use crate::Name;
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
use crate::def::codeflow::CodeFlowGraph;
use crate::def::codeflow::FlowNode;
use crate::def::codeflow::FlowNodeId;
use crate::def::codeflow::code_flow_graph;
use crate::def::resolver::Export;
use crate::def::resolver::Resolver;
use crate::def::scope::ExecutionScopeId;
use crate::def::scope::FunctionDef;
use crate::def::scope::LoadItemDef;
use crate::def::scope::ParameterDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::def::scope::VariableDef;
use crate::def::scope::module_scopes;
use crate::display::DisplayWithDb;
use crate::module;
use crate::source_map;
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
use crate::typeck::assign_tys;
use crate::typeck::builtins::BuiltinFunctionParam;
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

#[derive(Clone, Copy)]
struct FlowReference<'a> {
    cfg: &'a CodeFlowGraph,
    file: File,
    execution_scope: ExecutionScopeId,
    name: &'a Name,
    start_ty: &'a Ty,
}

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

            if matches!(
                self.cx.definition_is_used.get(&InFile {
                    file,
                    value: Either::Left(expr),
                }),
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
            if !self.cx.definition_is_used.contains_key(&InFile {
                file,
                value: Either::Right(stmt),
            }) {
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

        // The inference context is reset on input changes. Within one revision,
        // statement checks must run only once, just like expression inference.
        // Keep diagnostics from already cached expressions and other files.
        #[expect(
            clippy::set_contains_or_insert,
            reason = "only mark complete after all cancellable checks"
        )]
        if !self.cx.checked_files.contains(&file) {
            self.infer_all_exprs(file);
            self.infer_all_params(file);
            self.walk_stmts(file, &module.top_level);

            if !self.shared_state.options.allow_unused_definitions {
                self.report_unused_definitions(file);
            }
            self.cx.checked_files.insert(file);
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

    pub(super) fn unwind_if_cancelled(&self) {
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
                    );
                }
                ty
            }
            Expr::List { exprs } => {
                // Determine the full type of the list. If all of the specified elements are of the same type T, then
                // we assign the list the type `list[T]`. Otherwise, we assign it the type `list[Unknown]`.
                TyKind::List(self.get_common_type(file, exprs.iter().copied(), self.unknown_ty()))
                    .intern()
            }
            Expr::ListComp { expr, .. } => TyKind::List(self.infer_expr(file, *expr)).intern(),
            Expr::Dict { entries } => {
                // Determine the list of known string keys from the entries (up to 256 so large
                // rule `attrs = {...}` dicts still retain all attribute types).
                let known_keys = if entries.len() <= 256 {
                    let sm = source_map(self.db, file);
                    entries
                        .iter()
                        .filter_map(|entry| match &curr_module[entry.key] {
                            Expr::Literal {
                                literal: Literal::String(s),
                            } => {
                                let mut val_ty = self.infer_expr(file, entry.value);
                                if let Some(key_ptr) = sm.expr_map_back.get(&entry.key) {
                                    val_ty = with_attr_source(
                                        val_ty,
                                        InFile {
                                            file,
                                            value: key_ptr.syntax_node_ptr(),
                                        },
                                    );
                                }
                                Some((*s, val_ty))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };

                let (key_ty, value_ty) = if entries.is_empty() {
                    (Ty::unknown(), Ty::unknown())
                } else {
                    let all_string_keys = if entries.len() <= 256 {
                        known_keys.len() == entries.len()
                    } else {
                        entries.iter().all(|entry| {
                            matches!(
                                &curr_module[entry.key],
                                Expr::Literal {
                                    literal: Literal::String(_),
                                }
                            )
                        })
                    };
                    let key_ty = if all_string_keys {
                        self.string_ty()
                    } else if entries.len() <= 256 {
                        Ty::union(entries.iter().map(|entry| self.infer_expr(file, entry.key)))
                    } else {
                        self.get_common_type(
                            file,
                            entries.iter().map(|entry| entry.key),
                            self.unknown_ty(),
                        )
                    };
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
            } => {
                if let Some(op) = op {
                    self.infer_unary_expr(file, expr, *unary_expr, *op)
                } else {
                    self.unknown_ty()
                }
            }
            Expr::Binary { lhs, rhs, op } => {
                if let Some(op) = op {
                    self.infer_binary_expr(file, expr, *lhs, *rhs, op.clone())
                } else {
                    self.unknown_ty()
                }
            }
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
                                if matches!(receiver_ty.kind(), TyKind::Union(_)) {
                                    let matching: SmallVec<[Ty; 2]> = fields
                                        .filter_map(|(f, ty)| (&f.name(db) == field).then_some(ty))
                                        .collect();
                                    (!matching.is_empty()).then(|| Ty::union(matching.into_iter()))
                                } else {
                                    fields.find_map(|(f, ty)| {
                                        if &f.name(db) == field { Some(ty) } else { None }
                                    })
                                }
                            })
                            .unwrap_or_else(|| {
                                match receiver_ty.kind() {
                                    TyKind::Struct(Some(Struct::FieldSignature { ty })) => {
                                        return ty.clone();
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
                                    TyKind::ProviderInstance(Provider::Builtin(p))
                                        if p.name(db).as_str() == "OutputGroupInfo" =>
                                    {
                                        let file_ty = builtin_types(db)
                                            .types(db)
                                            .get("File")
                                            .cloned()
                                            .unwrap_or_else(|| self.unknown_ty());
                                        return TyKind::Depset(file_ty).intern();
                                    }
                                    TyKind::Struct(_) | TyKind::ProviderInstance(_) => {
                                        return self.unknown_ty();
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
                let (target, value, name, per_key_ty) = match lhs_ty.kind() {
                    TyKind::Tuple(Tuple::Variable(ty)) => (&int_ty, ty, "tuple", None),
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
                    TyKind::List(ty) => (&int_ty, ty, "list", None),
                    TyKind::Dict(key_ty, value_ty, known_keys) => {
                        let per_key = match index_ty.kind() {
                            TyKind::String(Some(key_str)) => known_keys.as_ref().and_then(|lit| {
                                lit.known_keys
                                    .iter()
                                    .find(|(k, _)| k == key_str)
                                    .and_then(|(_, v)| (!v.is_unknown()).then(|| v.widen()))
                            }),
                            _ => None,
                        };
                        (key_ty, value_ty, "dict", per_key)
                    }
                    TyKind::String(_) => (&int_ty, &string_ty, "string", None),
                    TyKind::Bytes => (&int_ty, &int_ty, "bytes", None),
                    TyKind::Range => (&int_ty, &int_ty, "range", None),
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
                    per_key_ty.unwrap_or_else(|| value.clone())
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
                            let ty = self.infer_expr(file, *expr);
                            self.validate_unpacked_dict_arg(file, *expr, &ty);
                            ty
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
                        let has_kwargs_slot = slots
                            .slots
                            .iter()
                            .any(|s| matches!(s, Slot::KwargsDict { .. }));
                        let named_slot_names: SmallVec<[Name; 8]> = slots
                            .slots
                            .iter()
                            .filter_map(|s| match s {
                                Slot::Keyword { name, .. } => Some(name.clone()),
                                _ => None,
                            })
                            .collect();

                        // Validate argument types.
                        for (param, slot) in params.clone().zip(slots.slots.iter()) {
                            let hir_param = &module[param];
                            let param_ty =
                                resolve_type_ref_opt(self, hir_param.type_ref(), def.stmt());

                            match slot {
                                Slot::Positional { provider } => match provider {
                                    SlotProvider::Missing => {
                                        if !hir_param.is_optional() {
                                            let name = hir_param.name();
                                            if !name.is_missing() {
                                                missing_params.push(name.clone());
                                            }
                                        }
                                    }
                                    SlotProvider::Single(arg_expr, index) => {
                                        let ty = &arg_tys[*index];
                                        if !assign_tys(db, ty, &param_ty) {
                                            self.add_expr_diagnostic_error(file, *arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                        }
                                    }
                                    _ => {}
                                },
                                Slot::Keyword { name, provider, .. } => match provider {
                                    SlotProvider::Missing => {
                                        if !hir_param.is_optional() {
                                            let pname = hir_param.name();
                                            if !pname.is_missing() {
                                                missing_params.push(pname.clone());
                                            }
                                        }
                                    }
                                    SlotProvider::Single(arg_expr, index) => {
                                        let ty = &arg_tys[*index];
                                        if !assign_tys(db, ty, &param_ty) {
                                            self.add_expr_diagnostic_error(file, *arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                        }
                                    }
                                    SlotProvider::KwargsDict(kw_expr, index) => {
                                        self.validate_kwargs_dict_keyword_slot(
                                            file,
                                            *kw_expr,
                                            name,
                                            &arg_tys[*index],
                                            &param_ty,
                                        );
                                    }
                                    SlotProvider::ArgsList(_, _) => {}
                                },
                                Slot::ArgsList { providers, .. } => {
                                    for provider in providers {
                                        if let SlotProvider::Single(arg_expr, index) = provider {
                                            let ty = &arg_tys[*index];
                                            if !assign_tys(db, ty, &param_ty) {
                                                self.add_expr_diagnostic_error(file, *arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                            }
                                        }
                                    }
                                }
                                Slot::KwargsDict { providers } => {
                                    let is_unannotated_kwargs = hir_param.type_ref().is_none();
                                    for provider in providers {
                                        match provider {
                                            SlotProvider::Single(arg_expr, index) => {
                                                let ty = &arg_tys[*index];
                                                if !assign_tys(db, ty, &param_ty) {
                                                    self.add_expr_diagnostic_error(file, *arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                                } else if is_unannotated_kwargs
                                                    && let Argument::Keyword { name, .. } =
                                                        &args[*index]
                                                    && !name.is_missing()
                                                {
                                                    let mut visited = FxHashSet::default();
                                                    if let Some(expected_ty) = self
                                                        .expected_strict_forwarded_kwarg_ty(
                                                            def,
                                                            name,
                                                            0,
                                                            &mut visited,
                                                        )
                                                        && !assign_tys(db, ty, &expected_ty)
                                                    {
                                                        self.add_expr_diagnostic_error(file, *arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), expected_ty.display(self.db).alt()));
                                                    }
                                                }
                                            }
                                            SlotProvider::KwargsDict(kw_expr, index) => {
                                                self.validate_kwargs_dict_slot_provider(
                                                    file,
                                                    *kw_expr,
                                                    &arg_tys[*index],
                                                    &param_ty,
                                                    &named_slot_names,
                                                );
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }

                        if !has_kwargs_slot {
                            self.validate_unpacked_dict_extra_keys(
                                file,
                                args,
                                &arg_tys,
                                &named_slot_names,
                            );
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

                        if let Some(merged) =
                            try_eval_dict_merge_call(db, file, def, args, &arg_tys)
                        {
                            merged
                        } else {
                            self.infer_func_call_ret_ty(def, &slots, &arg_tys)
                        }
                    }
                    TyKind::IntrinsicFunction(func, subst) => {
                        let params = func.params(db);
                        let mut slots: Slots = params[..].into();
                        let errors = slots.assign_args(args, None).0;

                        for error in errors {
                            self.add_expr_diagnostic_error(file, error.expr, error.message);
                        }

                        let has_kwargs_slot = slots
                            .slots
                            .iter()
                            .any(|s| matches!(s, Slot::KwargsDict { .. }));
                        let named_slot_names: SmallVec<[Name; 8]> = slots
                            .slots
                            .iter()
                            .filter_map(|s| match s {
                                Slot::Keyword { name, .. } => Some(name.clone()),
                                _ => None,
                            })
                            .collect();

                        // Validate argument types.
                        for (param, slot) in params.iter().zip(slots.slots) {
                            let param_ty = match param {
                                IntrinsicFunctionParam::Positional { ty, .. }
                                | IntrinsicFunctionParam::Keyword { ty, .. }
                                | IntrinsicFunctionParam::ArgsList { ty } => ty.clone(),
                                IntrinsicFunctionParam::KwargsDict => self.any_ty(),
                            }
                            .substitute(&subst.args);

                            match slot {
                                Slot::Positional { provider } => match provider {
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
                                    SlotProvider::Single(arg_expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &param_ty) {
                                            self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                        }
                                    }
                                    _ => {}
                                },
                                Slot::Keyword { name, provider, .. } => match provider {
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
                                    SlotProvider::Single(arg_expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &param_ty) {
                                            self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                        }
                                        if let IntrinsicFunctionParam::Keyword {
                                            name,
                                            deprecated,
                                            ..
                                        } = param
                                            && *deprecated
                                        {
                                            let source_map = source_map(self.db, file);
                                            let arg_name_node = source_map
                                                .expr_map_back
                                                .get(&arg_expr)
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
                                    SlotProvider::KwargsDict(kw_expr, index) => {
                                        self.validate_kwargs_dict_keyword_slot(
                                            file,
                                            kw_expr,
                                            &name,
                                            &arg_tys[index],
                                            &param_ty,
                                        );
                                    }
                                    SlotProvider::ArgsList(_, _) => {}
                                },
                                Slot::ArgsList { providers, .. } => {
                                    for provider in providers {
                                        if let SlotProvider::Single(arg_expr, index) = provider {
                                            let ty = &arg_tys[index];
                                            if !assign_tys(db, ty, &param_ty) {
                                                self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                            }
                                        }
                                    }
                                }
                                Slot::KwargsDict { providers } => {
                                    for provider in providers {
                                        match provider {
                                            SlotProvider::Single(arg_expr, index) => {
                                                let ty = &arg_tys[index];
                                                if !assign_tys(db, ty, &param_ty) {
                                                    self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                                }
                                            }
                                            SlotProvider::KwargsDict(kw_expr, index) => {
                                                self.validate_kwargs_dict_slot_provider(
                                                    file,
                                                    kw_expr,
                                                    &arg_tys[index],
                                                    &param_ty,
                                                    &named_slot_names,
                                                );
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }

                        if !has_kwargs_slot {
                            self.validate_unpacked_dict_extra_keys(
                                file,
                                args,
                                &arg_tys,
                                &named_slot_names,
                            );
                        }

                        let dict_method_ret = if let Expr::Dot {
                            expr: receiver,
                            field,
                        } = &module(db, file)[*callee]
                        {
                            let receiver_ty = self.infer_expr(file, *receiver);
                            self.infer_dict_method_ret_ty(
                                &receiver_ty,
                                field.as_str(),
                                args,
                                &arg_tys,
                            )
                        } else {
                            None
                        };

                        dict_method_ret
                            .or_else(|| {
                                if !func.is_dict_constructor(db) {
                                    return None;
                                }
                                let mapped_tys: Vec<Ty> = args
                                    .iter()
                                    .zip(arg_tys.iter())
                                    .map(|(arg, ty)| match arg {
                                        Argument::Keyword { expr, .. } => {
                                            keyword_arg_name_ptr(db, file, *expr).map_or_else(
                                                || ty.clone(),
                                                |src| with_attr_source(ty.clone(), src),
                                            )
                                        }
                                        _ => ty.clone(),
                                    })
                                    .collect();
                                func.maybe_unique_ret_type(db, args.iter().zip(mapped_tys.iter()))
                            })
                            .or_else(|| func.maybe_unique_ret_type(db, args_with_ty))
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
                        let has_kwargs_slot = slots
                            .slots
                            .iter()
                            .any(|s| matches!(s, Slot::KwargsDict { .. }));
                        let named_slot_names: SmallVec<[Name; 8]> = slots
                            .slots
                            .iter()
                            .filter_map(|s| match s {
                                Slot::Keyword { name, .. } => Some(name.clone()),
                                _ => None,
                            })
                            .collect();

                        // Validate argument types.
                        for (param, slot) in params.iter().zip(slots.slots) {
                            let param_ty = resolve_type_ref_opt(self, param.type_ref(), None);
                            match slot {
                                Slot::Positional { provider } => match provider {
                                    SlotProvider::Missing => {
                                        if param.is_mandatory() {
                                            let name = param.name();
                                            if !name.is_missing() {
                                                missing_params.push(name);
                                            }
                                        }
                                    }
                                    SlotProvider::Single(arg_expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &param_ty) {
                                            self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                        }
                                    }
                                    _ => {}
                                },
                                Slot::Keyword { name, provider, .. } => match provider {
                                    SlotProvider::Missing => {
                                        if param.is_mandatory() {
                                            let pname = param.name();
                                            if !pname.is_missing() {
                                                missing_params.push(pname);
                                            }
                                        }
                                    }
                                    SlotProvider::Single(arg_expr, index) => {
                                        let ty = &arg_tys[index];
                                        if !assign_tys(db, ty, &param_ty) {
                                            self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                        }
                                    }
                                    SlotProvider::KwargsDict(kw_expr, index) => {
                                        self.validate_kwargs_dict_keyword_slot(
                                            file,
                                            kw_expr,
                                            &name,
                                            &arg_tys[index],
                                            &param_ty,
                                        );
                                    }
                                    SlotProvider::ArgsList(_, _) => {}
                                },
                                Slot::ArgsList { providers, .. } => {
                                    for provider in providers {
                                        if let SlotProvider::Single(arg_expr, index) = provider {
                                            let ty = &arg_tys[index];
                                            if !assign_tys(db, ty, &param_ty) {
                                                self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                            }
                                        }
                                    }
                                }
                                Slot::KwargsDict { providers } => {
                                    for provider in providers {
                                        match provider {
                                            SlotProvider::Single(arg_expr, index) => {
                                                let ty = &arg_tys[index];
                                                if !assign_tys(db, ty, &param_ty) {
                                                    self.add_expr_diagnostic_error(file, arg_expr, format!("Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"", ty.display(self.db).alt(), param_ty.display(self.db).alt()));
                                                }
                                            }
                                            SlotProvider::KwargsDict(kw_expr, index) => {
                                                self.validate_kwargs_dict_slot_provider(
                                                    file,
                                                    kw_expr,
                                                    &arg_tys[index],
                                                    &param_ty,
                                                    &named_slot_names,
                                                );
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }

                        if !has_kwargs_slot {
                            self.validate_unpacked_dict_extra_keys(
                                file,
                                args,
                                &arg_tys,
                                &named_slot_names,
                            );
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
                                    SlotProvider::KwargsDict(kw_expr, index) => {
                                        self.validate_kwargs_dict_keyword_slot(
                                            file,
                                            kw_expr,
                                            name,
                                            &arg_tys[index],
                                            &expected_ty,
                                        );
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
                                    SlotProvider::KwargsDict(kw_expr, index) => {
                                        self.validate_kwargs_dict_keyword_slot(
                                            file,
                                            kw_expr,
                                            &data.name,
                                            &arg_tys[index],
                                            &expected_ty,
                                        );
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
                        for arg in args {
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
                                    SlotProvider::KwargsDict(kw_expr, index) => {
                                        self.validate_kwargs_dict_keyword_slot(
                                            file,
                                            kw_expr,
                                            name,
                                            &arg_tys[index],
                                            &expected_ty,
                                        );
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
                                TyKind::Subrule(subrule) => {
                                    if let Some(f) = &subrule.implementation {
                                        self.infer_func_ret_ty(f)
                                    } else {
                                        self.unknown_ty()
                                    }
                                }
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
                        );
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
            Expr::Missing => self.unknown_ty(),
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
                for ty in tys {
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
                (TyKind::Float, TyKind::Int(_) | TyKind::Float, _)
                | (TyKind::Int(_), TyKind::Float, _) => Some(self.float_ty()),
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
                        merge_dict_literals(lhs_lit.as_ref(), rhs_lit.as_ref()),
                    ))
                }
                _ => None,
            },
            BinaryOp::MemberOp(_) => match rhs_kind {
                TyKind::List(_)
                | TyKind::Tuple(_)
                | TyKind::Dict(_, _, _)
                | TyKind::String(_)
                | TyKind::Bytes
                | TyKind::Protocol(Protocol::Sequence(_))
                | TyKind::Target => Some(self.bool_ty()),
                TyKind::BuiltinType(ty, _) if ty.indexable_by(self.db).is_some() => {
                    Some(self.bool_ty())
                }
                _ => None,
            },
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
                    return Ty::dict(k.clone(), v.clone(), Some(Arc::clone(lit)));
                }
                _ => {}
            }
        }

        if matches!(
            op,
            BinaryOp::Arith(_) | BinaryOp::Bitwise(_) | BinaryOp::MemberOp(_)
        ) && (matches!(lhs_kind, TyKind::Union(_)) || matches!(rhs_kind, TyKind::Union(_)))
        {
            let lhs_variants: SmallVec<[Ty; 2]> = if let TyKind::Union(tys) = lhs_kind {
                tys.clone()
            } else {
                smallvec![lhs_effective.clone()]
            };
            let rhs_variants: SmallVec<[Ty; 2]> = if let TyKind::Union(tys) = rhs_kind {
                tys.clone()
            } else {
                smallvec![rhs_effective.clone()]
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
                return self.unknown_ty();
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
                (TyKind::Float, TyKind::Int(_) | TyKind::Float, _)
                | (TyKind::Int(_), TyKind::Float, _) => self.float_ty(),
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
                    Ty::dict(
                        key_ty,
                        value_ty,
                        merge_dict_literals(lhs_lit.as_ref(), rhs_lit.as_ref()),
                    )
                }
                _ => unknown(),
            },
            BinaryOp::MemberOp(_) => {
                let supports_in = matches!(
                    rhs_kind,
                    TyKind::List(_)
                        | TyKind::Tuple(_)
                        | TyKind::Dict(_, _, _)
                        | TyKind::String(_)
                        | TyKind::Bytes
                        | TyKind::Protocol(Protocol::Sequence(_))
                        | TyKind::Target
                ) || matches!(
                    rhs_kind,
                    TyKind::BuiltinType(ty, _) if ty.indexable_by(db).is_some()
                );
                if !supports_in {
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
                (TyKind::Bool(Some(lhs)), TyKind::Bool(Some(rhs))) => {
                    TyKind::Bool(Some(*lhs || *rhs)).intern()
                }
                (TyKind::Bool(Some(false)) | TyKind::Int(Some(0)) | TyKind::None, _) => rhs,
                (TyKind::Tuple(Tuple::Simple(tys)), _) if tys.is_empty() => rhs,
                (TyKind::String(Some(s)), _) if s.value(db).is_empty() => rhs,
                _ => {
                    let stripped_lhs = self.strip_falsy_ty(&lhs);
                    if matches!(stripped_lhs.kind(), TyKind::Never) {
                        rhs
                    } else {
                        Ty::union([stripped_lhs, rhs].into_iter())
                    }
                }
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
                    let transient = self.infer_source_expr_assign(
                        file,
                        source,
                        expected_ty,
                        execution_scope,
                        Some(expr),
                    );
                    transient.or_else(|| {
                        self.cx
                            .type_of_expr
                            .get(&FileExprId::new(file, expr))
                            .cloned()
                    })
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
        target: Option<ExprId>,
    ) -> Option<Ty> {
        let key = FileExprId::new(file, source);
        if self.cx.source_assign_done.contains(&key) {
            return None;
        }
        if !self.cx.source_assign_in_progress.insert(key) {
            return None;
        }
        let target_ty =
            self.infer_source_expr_assign_inner(file, source, expected_ty, execution_scope, target);
        self.cx.source_assign_in_progress.remove(&key);
        if self.cx.active_params.is_empty() && self.cx.flow_node_in_progress.is_empty() {
            self.cx.source_assign_done.insert(key);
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
                        if (def_execution_scope != ExecutionScopeId::Module
                            || name.as_str().starts_with('_'))
                            && let (
                                ScopeHirId::Expr(usage_expr),
                                ScopeDef::Variable(VariableDef {
                                    file: def_file,
                                    expr: def_expr,
                                    ..
                                }),
                            ) = (hir_id, def.def)
                            && *def_file == file
                            && usage_expr != *def_expr
                            && shares_enclosing_for_loop(self.db, file, usage_expr, *def_expr)
                        {
                            self.cx.definition_is_used.insert(
                                InFile {
                                    file: *def_file,
                                    value: Either::Left(*def_expr),
                                },
                                true,
                            );
                        }
                        continue;
                    }
                    let ty = match def.def {
                        ScopeDef::Variable(VariableDef { file, expr, source }) => {
                            if (def_execution_scope != ExecutionScopeId::Module
                                || name.as_str().starts_with('_'))
                                && let ScopeHirId::Expr(usage_expr) = hir_id
                            {
                                let key = InFile {
                                    file: *file,
                                    value: Either::Left(*expr),
                                };
                                if usage_expr != *expr {
                                    self.cx.definition_is_used.insert(key, true);
                                }
                            }

                            if self.shared_state.options.use_code_flow_analysis {
                                var_defs.push((file, *expr, *source));
                                continue;
                            }
                            self.infer_assign(*file, *expr, *source, None, def_execution_scope)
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
                let effective_ty =
                    if known_ty.is_some() && self.shared_state.options.use_code_flow_analysis {
                        // Avoid polluting reassigned parameter/known types with `expected_ty` before code-flow narrowing.
                        Ty::union(var_defs.into_iter().map(|(file, expr, source)| {
                            self.infer_assign(*file, expr, source, None, def_execution_scope)
                        }))
                    } else {
                        Ty::union(var_defs.into_iter().map(|(file, expr, source)| {
                            self.infer_assign(
                                *file,
                                expr,
                                source,
                                known_ty.clone(),
                                def_execution_scope,
                            )
                        }))
                    };

                if let Some(known) = known_ty {
                    if !self.shared_state.options.use_code_flow_analysis {
                        return Some(known);
                    }
                    return Some(
                        self.infer_name_from_code_flow(
                            file,
                            name,
                            hir_id,
                            curr_execution_scope,
                            &known,
                        )
                        .unwrap_or(known),
                    );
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
                    ScopeDef::Function(def) => TyKind::Function(def).intern(),
                    ScopeDef::LoadItem(def) => self.infer_load_item(def.file, def.load_item),
                    ScopeDef::Parameter(_) => return None,
                });
            }
        };

        if !self.shared_state.options.use_code_flow_analysis {
            return Some(effective_ty);
        }

        let start_ty = if def_execution_scope == curr_execution_scope {
            self.unbound_ty()
        } else {
            effective_ty.clone()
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
        let usage = usage.into();
        let Some(start_node) = cfg.hir_to_flow_node.get(&usage) else {
            return Some(TyKind::Never.intern());
        };
        let reference = FlowReference {
            cfg,
            file,
            execution_scope,
            name,
            start_ty,
        };
        self.infer_ref_from_flow_node(reference, *start_node, &mut FxHashMap::default())
    }

    /// Returning `None` here means that code-flow analysis failed and that a fallback type should
    /// be returned instead.
    fn infer_ref_from_flow_node(
        &mut self,
        reference: FlowReference<'_>,
        start_node: FlowNodeId,
        provisional: &mut FxHashMap<FlowNodeId, Option<Ty>>,
    ) -> Option<Ty> {
        let FlowReference {
            cfg,
            file,
            execution_scope,
            name,
            start_ty,
        } = reference;
        if let Some(res) = provisional.get(&start_node) {
            return res.clone();
        }
        if let Some(res) =
            self.read_cached_ref_type_at_flow_node(file, execution_scope, name, start_node)
        {
            return res;
        }

        let mut curr_node_id = start_node;
        let res = 'outer: loop {
            self.unwind_if_cancelled();
            let curr_node = &cfg.flow_nodes[curr_node_id];
            let curr_node_ty = match &curr_node {
                FlowNode::Start => start_ty.clone(),
                FlowNode::Assign {
                    expr,
                    name: node_name,
                    source,
                    is_aug_add,
                    antecedent,
                    execution_scope: assign_execution_scope,
                } => {
                    // We need to do the extra check for the execution scope here to handle execution scopes from things
                    // like list/dict comprehensions.
                    if name != node_name || execution_scope != *assign_execution_scope {
                        curr_node_id = *antecedent;
                        continue;
                    }

                    if self
                        .cx
                        .source_assign_in_progress
                        .contains(&FileExprId::new(file, *source))
                    {
                        return self
                            .cx
                            .type_of_expr
                            .get(&FileExprId::new(file, *expr))
                            .cloned();
                    }

                    let transient_ty = self.infer_source_expr_assign(
                        file,
                        *source,
                        None,
                        execution_scope,
                        Some(*expr),
                    );
                    let rhs_ty = transient_ty
                        .or_else(|| {
                            self.cx
                                .type_of_expr
                                .get(&FileExprId::new(file, *expr))
                                .cloned()
                        })
                        .unwrap_or_else(Ty::never);

                    if *is_aug_add {
                        let prev_ty =
                            self.infer_ref_from_flow_node(reference, *antecedent, provisional);
                        let combined = match prev_ty {
                            Some(prev)
                                if !matches!(
                                    prev.kind(),
                                    TyKind::Never | TyKind::Unbound | TyKind::Unknown | TyKind::Any
                                ) =>
                            {
                                if matches!(rhs_ty.kind(), TyKind::Unknown | TyKind::Any) {
                                    prev
                                } else {
                                    self.check_binary_op_pair(
                                        &BinaryOp::Arith(ArithOp::Add),
                                        &prev,
                                        &rhs_ty,
                                    )
                                    .unwrap_or(rhs_ty)
                                }
                            }
                            _ => rhs_ty,
                        };
                        if self.cx.flow_node_in_progress.is_empty()
                            && self.cx.active_params.is_empty()
                        {
                            self.set_expr_type(file, *expr, combined.clone());
                        }
                        combined
                    } else {
                        rhs_ty
                    }
                }
                FlowNode::Branch { antecedents } => {
                    let mut antecedent_tys = Vec::with_capacity(antecedents.len());
                    for antecedent in antecedents {
                        match self.infer_ref_from_flow_node(reference, *antecedent, provisional) {
                            Some(antecedent_ty) => {
                                antecedent_tys.push(antecedent_ty);
                            }
                            None => break 'outer None,
                        }
                    }
                    Ty::union(antecedent_tys.into_iter())
                }
                FlowNode::Loop { antecedents } => {
                    let key = CodeFlowCacheKey {
                        file,
                        execution_scope,
                        name: name.clone(),
                        flow_node: curr_node_id,
                    };
                    if let Some(in_progress_ty) = self.cx.flow_node_in_progress.get(&key).cloned() {
                        return Some(in_progress_ty);
                    }
                    if antecedents.is_empty() {
                        Ty::never()
                    } else {
                        self.cx
                            .flow_node_in_progress
                            .insert(key.clone(), Ty::never());
                        // Loop entry and back edges assume different provisional
                        // types. Neither assumption is valid outside this loop.
                        let mut loop_cache = FxHashMap::default();
                        let Some(entry_ty) = self.infer_ref_from_flow_node(
                            reference,
                            antecedents[0],
                            &mut loop_cache,
                        ) else {
                            self.cx.flow_node_in_progress.remove(&key);
                            break 'outer None;
                        };
                        self.cx
                            .flow_node_in_progress
                            .insert(key.clone(), entry_ty.clone());

                        loop_cache.clear();
                        let mut antecedent_tys = Vec::with_capacity(antecedents.len());
                        antecedent_tys.push(entry_ty);
                        let mut failed = false;
                        for antecedent in &antecedents[1..] {
                            if let Some(antecedent_ty) = self.infer_ref_from_flow_node(
                                reference,
                                *antecedent,
                                &mut loop_cache,
                            ) {
                                antecedent_tys.push(antecedent_ty);
                            } else {
                                failed = true;
                                break;
                            }
                        }
                        self.cx.flow_node_in_progress.remove(&key);
                        if failed {
                            break 'outer None;
                        }
                        Ty::union(antecedent_tys.into_iter())
                    }
                }
                FlowNode::Condition {
                    expr,
                    is_true,
                    antecedent,
                } => {
                    let Some(base_ty) =
                        self.infer_ref_from_flow_node(reference, *antecedent, provisional)
                    else {
                        break 'outer None;
                    };
                    self.narrow_ty_by_condition(file, name, &base_ty, *expr, *is_true)
                }
                FlowNode::Call { expr, antecedent } => {
                    if self.call_expr_returns_never(file, *expr) {
                        Ty::never()
                    } else {
                        curr_node_id = *antecedent;
                        continue;
                    }
                }
                FlowNode::Unreachable => Ty::never(),
            };

            break Some(curr_node_ty);
        };

        if self.cx.flow_node_in_progress.is_empty()
            && self.cx.source_assign_in_progress.is_empty()
            && self.cx.active_params.is_empty()
        {
            self.cache_ref_type_at_flow_node(file, execution_scope, name, start_node, res)
        } else {
            // Different branches often share a predecessor. Memoize within
            // this reference only: assignments and parameter inference can
            // change its type before the next reference is evaluated.
            provisional.insert(start_node, res.clone());
            res
        }
    }

    fn call_expr_returns_never(&mut self, file: File, expr: ExprId) -> bool {
        #[cfg(test)]
        super::tests::record_termination_visit();
        super::termination::returns_never(self, file, expr)
    }

    fn strip_falsy_ty(&self, ty: &Ty) -> Ty {
        let is_definitely_falsy = |t: &Ty| match t.kind() {
            TyKind::None | TyKind::Bool(Some(false)) => true,
            TyKind::Int(Some(0)) => true,
            TyKind::String(Some(s)) => s.value(self.db).is_empty(),
            TyKind::Tuple(Tuple::Simple(tys)) => tys.is_empty(),
            _ => false,
        };
        match ty.kind() {
            TyKind::Union(tys) => {
                Ty::union(tys.iter().filter(|t| !is_definitely_falsy(t)).cloned())
            }
            _ if is_definitely_falsy(ty) => Ty::never(),
            _ => ty.clone(),
        }
    }

    fn strip_truthy_ty(&self, ty: &Ty) -> Ty {
        let is_definitely_truthy = |t: &Ty| match t.kind() {
            TyKind::Bool(Some(true)) => true,
            TyKind::Int(Some(n)) => *n != 0,
            TyKind::String(Some(s)) => !s.value(self.db).is_empty(),
            TyKind::Tuple(Tuple::Simple(tys)) => !tys.is_empty(),
            TyKind::Function(_)
            | TyKind::BuiltinFunction(_)
            | TyKind::IntrinsicFunction(_, _)
            | TyKind::Rule(_)
            | TyKind::Macro(_)
            | TyKind::Subrule(_)
            | TyKind::Provider(_)
            | TyKind::ProviderRawConstructor(_, _)
            | TyKind::Tag(_)
            | TyKind::ModuleExtension(_)
            | TyKind::Struct(_) => true,
            _ => false,
        };
        match ty.kind() {
            TyKind::Union(tys) => {
                Ty::union(tys.iter().filter(|t| !is_definitely_truthy(t)).cloned())
            }
            _ if is_definitely_truthy(ty) => Ty::never(),
            _ => ty.clone(),
        }
    }

    fn unwrap_paren_expr(file_module: &crate::def::Module, mut expr: ExprId) -> ExprId {
        while let Expr::Paren { expr: inner } = &file_module[expr] {
            expr = *inner;
        }
        expr
    }

    fn is_none_expr(file_module: &crate::def::Module, expr: ExprId) -> bool {
        matches!(
            &file_module[Self::unwrap_paren_expr(file_module, expr)],
            Expr::Literal {
                literal: Literal::None
            }
        ) || matches!(
            &file_module[Self::unwrap_paren_expr(file_module, expr)],
            Expr::Name { name } if name.as_str() == "None"
        )
    }

    fn expr_as_target_name(
        file_module: &crate::def::Module,
        expr: ExprId,
        target_name: &Name,
    ) -> bool {
        matches!(
            &file_module[Self::unwrap_paren_expr(file_module, expr)],
            Expr::Name { name } if name == target_name
        )
    }

    fn expr_as_type_call_target(
        file_module: &crate::def::Module,
        expr: ExprId,
        target_name: &Name,
    ) -> bool {
        let expr = Self::unwrap_paren_expr(file_module, expr);
        let Expr::Call { callee, args } = &file_module[expr] else {
            return false;
        };
        let Expr::Name { name } = &file_module[Self::unwrap_paren_expr(file_module, *callee)]
        else {
            return false;
        };
        if name.as_str() != "type" || args.len() != 1 {
            return false;
        }
        matches!(
            &args[0],
            Argument::Simple { expr: arg_expr }
                if Self::expr_as_target_name(file_module, *arg_expr, target_name)
        )
    }

    fn type_name_from_expr(
        &self,
        file_module: &crate::def::Module,
        expr: ExprId,
    ) -> Option<String> {
        let expr = Self::unwrap_paren_expr(file_module, expr);
        match &file_module[expr] {
            Expr::Literal {
                literal: Literal::String(s),
            } => Some(s.value(self.db).to_string()),
            Expr::Call { callee, args } => {
                let Expr::Name { name } =
                    &file_module[Self::unwrap_paren_expr(file_module, *callee)]
                else {
                    return None;
                };
                if name.as_str() != "type" || args.len() != 1 {
                    return None;
                }
                let Argument::Simple { expr: inner } = &args[0] else {
                    return None;
                };
                let inner = Self::unwrap_paren_expr(file_module, *inner);
                let type_name = match &file_module[inner] {
                    Expr::Tuple { .. } => "tuple",
                    Expr::List { .. } => "list",
                    Expr::Dict { .. } => "dict",
                    Expr::Literal {
                        literal: Literal::String(_),
                    } => "string",
                    Expr::Literal {
                        literal: Literal::Int(_),
                    } => "int",
                    Expr::Literal {
                        literal: Literal::Bool(_),
                    } => "bool",
                    Expr::Literal {
                        literal: Literal::Float,
                    } => "float",
                    Expr::Literal {
                        literal: Literal::None,
                    } => "NoneType",
                    Expr::Literal {
                        literal: Literal::Bytes,
                    } => "bytes",
                    _ => return None,
                };
                Some(type_name.to_string())
            }
            _ => None,
        }
    }

    fn literal_expr_to_ty(&self, file_module: &crate::def::Module, expr: ExprId) -> Option<Ty> {
        let expr = Self::unwrap_paren_expr(file_module, expr);
        match &file_module[expr] {
            Expr::Literal {
                literal: Literal::None,
            } => Some(self.none_ty()),
            Expr::Name { name } if name.as_str() == "None" => Some(self.none_ty()),
            Expr::Literal {
                literal: Literal::Bool(b),
            } => Some(TyKind::Bool(Some(*b)).intern()),
            Expr::Literal {
                literal: Literal::Int(i),
            } => i64::try_from(*i)
                .ok()
                .map(|v| TyKind::Int(Some(v)).intern()),
            Expr::Literal {
                literal: Literal::String(s),
            } => Some(TyKind::String(Some(*s)).intern()),
            Expr::Unary {
                op: Some(UnaryOp::Arith(ast::UnaryArithOp::Sub)),
                expr: inner,
            } => match &file_module[Self::unwrap_paren_expr(file_module, *inner)] {
                Expr::Literal {
                    literal: Literal::Int(i),
                } => i64::try_from(*i)
                    .ok()
                    .and_then(i64::checked_neg)
                    .map(|v| TyKind::Int(Some(v)).intern()),
                _ => None,
            },
            _ => None,
        }
    }

    fn literal_string_expr(
        &self,
        file_module: &crate::def::Module,
        expr: ExprId,
    ) -> Option<String> {
        match &file_module[Self::unwrap_paren_expr(file_module, expr)] {
            Expr::Literal {
                literal: Literal::String(s),
            } => Some(s.value(self.db).to_string()),
            _ => None,
        }
    }

    fn narrow_ty_eq_literal(ty: &Ty, lit_ty: &Ty) -> Ty {
        let matches_lit = |t: &Ty| match (t.kind(), lit_ty.kind()) {
            (TyKind::Any | TyKind::Unknown, _) => true,
            (TyKind::None, TyKind::None) => true,
            (TyKind::Bool(None), TyKind::Bool(_)) => true,
            (TyKind::Bool(Some(a)), TyKind::Bool(Some(b))) => a == b,
            (TyKind::Int(None), TyKind::Int(_)) => true,
            (TyKind::Int(Some(a)), TyKind::Int(Some(b))) => a == b,
            (TyKind::String(None), TyKind::String(_)) => true,
            (TyKind::String(Some(a)), TyKind::String(Some(b))) => a == b,
            _ => false,
        };
        match ty.kind() {
            TyKind::Union(tys) => {
                if tys.iter().any(matches_lit) {
                    lit_ty.clone()
                } else {
                    Ty::never()
                }
            }
            _ if matches_lit(ty) => lit_ty.clone(),
            _ => Ty::never(),
        }
    }

    fn narrow_ty_ne_literal(ty: &Ty, lit_ty: &Ty) -> Ty {
        let subtract_from = |t: &Ty| -> Ty {
            match (t.kind(), lit_ty.kind()) {
                (TyKind::None, TyKind::None) => Ty::never(),
                (TyKind::Bool(None), TyKind::Bool(Some(b))) => TyKind::Bool(Some(!b)).intern(),
                (TyKind::Bool(Some(a)), TyKind::Bool(Some(b))) if a == b => Ty::never(),
                (TyKind::Int(Some(a)), TyKind::Int(Some(b))) if a == b => Ty::never(),
                (TyKind::String(Some(a)), TyKind::String(Some(b))) if a == b => Ty::never(),
                _ => t.clone(),
            }
        };
        match ty.kind() {
            TyKind::Union(tys) => Ty::union(tys.iter().map(subtract_from)),
            _ => subtract_from(ty),
        }
    }

    fn ty_matches_type_name(&self, ty: &Ty, type_name: &str) -> Option<bool> {
        Some(match type_name {
            "string" => matches!(ty.kind(), TyKind::String(_)),
            "int" => matches!(ty.kind(), TyKind::Int(_)),
            "float" => matches!(ty.kind(), TyKind::Float),
            "bool" => matches!(ty.kind(), TyKind::Bool(_)),
            "NoneType" => matches!(ty.kind(), TyKind::None),
            "list" => matches!(ty.kind(), TyKind::List(_)),
            "dict" => matches!(ty.kind(), TyKind::Dict(_, _, _)),
            "tuple" => matches!(ty.kind(), TyKind::Tuple(_)),
            "depset" => matches!(ty.kind(), TyKind::Depset(_)),
            "function" => matches!(ty.kind(), TyKind::Function(_)),
            "builtin_function_or_method" => matches!(
                ty.kind(),
                TyKind::BuiltinFunction(_) | TyKind::IntrinsicFunction(_, _)
            ),
            "struct" => matches!(ty.kind(), TyKind::Struct(_)),
            "range" => matches!(ty.kind(), TyKind::Range),
            "bytes" => matches!(ty.kind(), TyKind::Bytes),
            "Target" => matches!(ty.kind(), TyKind::Target),
            "rule" => matches!(ty.kind(), TyKind::Rule(_)),
            "provider" => matches!(ty.kind(), TyKind::Provider(_)),
            other => match ty.kind() {
                TyKind::BuiltinType(b, _) => b.name(self.db).as_str() == other,
                TyKind::ProviderInstance(Provider::Builtin(p)) => p.name(self.db).as_str() == other,
                _ if builtin_types(self.db).types(self.db).contains_key(other) => false,
                _ => return None,
            },
        })
    }

    fn concrete_ty_for_type_name(&self, type_name: &str) -> Option<Ty> {
        Some(match type_name {
            "string" => self.string_ty(),
            "int" => self.int_ty(),
            "float" => self.float_ty(),
            "bool" => self.bool_ty(),
            "NoneType" => self.none_ty(),
            "list" => Ty::list(self.unknown_ty()),
            "dict" => Ty::dict(self.unknown_ty(), self.unknown_ty(), None),
            "tuple" => TyKind::Tuple(Tuple::Variable(self.unknown_ty())).intern(),
            "depset" => TyKind::Depset(self.unknown_ty()).intern(),
            "function" | "builtin_function_or_method" => {
                TyKind::Protocol(Protocol::Callable).intern()
            }
            "struct" => TyKind::Struct(None).intern(),
            "range" => TyKind::Range.intern(),
            "bytes" => self.bytes_ty(),
            "Target" => TyKind::Target.intern(),
            "rule" => TyKind::Rule(crate::typeck::Rule {
                kind: RuleKind::Build,
                doc: None,
                attrs: None,
            })
            .intern(),
            "provider" => self.unknown_ty(),
            other => builtin_types(self.db).types(self.db).get(other)?.clone(),
        })
    }

    fn narrow_ty_by_type_name(&self, ty: &Ty, type_name: &str, positive: bool) -> Ty {
        let Some(concrete) = self.concrete_ty_for_type_name(type_name) else {
            return ty.clone();
        };
        if positive {
            match ty.kind() {
                TyKind::Any | TyKind::Unknown => concrete,
                TyKind::Union(tys) => {
                    let mut matched = Vec::new();
                    let mut has_dynamic = false;
                    for variant in tys {
                        match variant.kind() {
                            TyKind::Any | TyKind::Unknown => has_dynamic = true,
                            _ if self.ty_matches_type_name(variant, type_name) == Some(true) => {
                                matched.push(variant.clone());
                            }
                            _ => {}
                        }
                    }
                    if !matched.is_empty() {
                        Ty::union(matched.into_iter())
                    } else if has_dynamic {
                        concrete
                    } else {
                        Ty::never()
                    }
                }
                _ if self.ty_matches_type_name(ty, type_name) == Some(true) => ty.clone(),
                _ => Ty::never(),
            }
        } else {
            match ty.kind() {
                TyKind::Union(tys) => Ty::union(
                    tys.iter()
                        .filter(|variant| {
                            self.ty_matches_type_name(variant, type_name) != Some(true)
                        })
                        .cloned(),
                ),
                _ if self.ty_matches_type_name(ty, type_name) == Some(true) => Ty::never(),
                _ => ty.clone(),
            }
        }
    }

    fn narrow_ty_by_condition(
        &self,
        file: File,
        target_name: &Name,
        ty: &Ty,
        cond: ExprId,
        is_true: bool,
    ) -> Ty {
        if matches!(ty.kind(), TyKind::Never | TyKind::Unbound) {
            return ty.clone();
        }
        let file_module = module(self.db, file);
        let cond = Self::unwrap_paren_expr(file_module, cond);
        match &file_module[cond] {
            Expr::Unary {
                op: Some(UnaryOp::Not),
                expr: inner,
            } => self.narrow_ty_by_condition(file, target_name, ty, *inner, !is_true),
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::Logic(LogicOp::And)),
            } => {
                if is_true {
                    let after_lhs = self.narrow_ty_by_condition(file, target_name, ty, *lhs, true);
                    self.narrow_ty_by_condition(file, target_name, &after_lhs, *rhs, true)
                } else {
                    let false_lhs = self.narrow_ty_by_condition(file, target_name, ty, *lhs, false);
                    let true_lhs = self.narrow_ty_by_condition(file, target_name, ty, *lhs, true);
                    let false_rhs =
                        self.narrow_ty_by_condition(file, target_name, &true_lhs, *rhs, false);
                    Ty::union([false_lhs, false_rhs].into_iter())
                }
            }
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::Logic(LogicOp::Or)),
            } => {
                if is_true {
                    let true_lhs = self.narrow_ty_by_condition(file, target_name, ty, *lhs, true);
                    let false_lhs = self.narrow_ty_by_condition(file, target_name, ty, *lhs, false);
                    let true_rhs =
                        self.narrow_ty_by_condition(file, target_name, &false_lhs, *rhs, true);
                    Ty::union([true_lhs, true_rhs].into_iter())
                } else {
                    let after_lhs = self.narrow_ty_by_condition(file, target_name, ty, *lhs, false);
                    self.narrow_ty_by_condition(file, target_name, &after_lhs, *rhs, false)
                }
            }
            Expr::Name { name } if name == target_name => {
                if is_true {
                    self.strip_falsy_ty(ty)
                } else {
                    self.strip_truthy_ty(ty)
                }
            }
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::Cmp(op @ (CmpOp::Eq | CmpOp::Ne))),
            } => {
                let effective_eq = (*op == CmpOp::Eq) == is_true;
                // Handle `type(x) == "..."` / `type(x) == type(())` (either operand order).
                let type_name_opt =
                    if Self::expr_as_type_call_target(file_module, *lhs, target_name) {
                        self.type_name_from_expr(file_module, *rhs)
                    } else if Self::expr_as_type_call_target(file_module, *rhs, target_name) {
                        self.type_name_from_expr(file_module, *lhs)
                    } else {
                        None
                    };
                if let Some(type_name) = type_name_opt {
                    return self.narrow_ty_by_type_name(ty, &type_name, effective_eq);
                }

                // Handle `x == None` / `x != None` / `x == <lit>` / `x != <lit>` (either order).
                let lit_ty_opt = if Self::expr_as_target_name(file_module, *lhs, target_name) {
                    if Self::is_none_expr(file_module, *rhs) {
                        Some(self.none_ty())
                    } else {
                        self.literal_expr_to_ty(file_module, *rhs)
                    }
                } else if Self::expr_as_target_name(file_module, *rhs, target_name) {
                    if Self::is_none_expr(file_module, *lhs) {
                        Some(self.none_ty())
                    } else {
                        self.literal_expr_to_ty(file_module, *lhs)
                    }
                } else {
                    None
                };
                if let Some(lit_ty) = lit_ty_opt {
                    return if effective_eq {
                        Self::narrow_ty_eq_literal(ty, &lit_ty)
                    } else {
                        Self::narrow_ty_ne_literal(ty, &lit_ty)
                    };
                }

                ty.clone()
            }
            Expr::Binary {
                lhs,
                rhs,
                op: Some(BinaryOp::MemberOp(op @ (MemberOp::In | MemberOp::NotIn))),
            } => {
                let effective_in = (*op == MemberOp::In) == is_true;
                let rhs_unwrapped = Self::unwrap_paren_expr(file_module, *rhs);
                let (Expr::Tuple { exprs: elems } | Expr::List { exprs: elems }) =
                    &file_module[rhs_unwrapped]
                else {
                    return ty.clone();
                };
                if Self::expr_as_type_call_target(file_module, *lhs, target_name) {
                    let Some(names) = elems
                        .iter()
                        .map(|e| self.literal_string_expr(file_module, *e))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return ty.clone();
                    };
                    if effective_in {
                        Ty::union(
                            names
                                .iter()
                                .map(|n| self.narrow_ty_by_type_name(ty, n, true)),
                        )
                    } else {
                        names.iter().fold(ty.clone(), |acc, n| {
                            self.narrow_ty_by_type_name(&acc, n, false)
                        })
                    }
                } else if Self::expr_as_target_name(file_module, *lhs, target_name) {
                    let Some(lit_tys) = elems
                        .iter()
                        .map(|e| self.literal_expr_to_ty(file_module, *e))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return ty.clone();
                    };
                    if effective_in {
                        Ty::union(lit_tys.iter().map(|l| Self::narrow_ty_eq_literal(ty, l)))
                    } else {
                        lit_tys
                            .iter()
                            .fold(ty.clone(), |acc, l| Self::narrow_ty_ne_literal(&acc, l))
                    }
                } else {
                    ty.clone()
                }
            }
            _ => ty.clone(),
        }
    }

    fn exists_flow_path(
        &mut self,
        cfg: &CodeFlowGraph,
        file: File,
        from_node: FlowNodeId,
        to_node: FlowNodeId,
    ) -> bool {
        self.unwind_if_cancelled();
        if from_node == to_node {
            true
        } else {
            match &cfg.flow_nodes[from_node] {
                FlowNode::Assign { antecedent, .. } | FlowNode::Condition { antecedent, .. } => {
                    self.exists_flow_path(cfg, file, *antecedent, to_node)
                }
                FlowNode::Branch { antecedents } => antecedents
                    .iter()
                    .any(|antecedent| self.exists_flow_path(cfg, file, *antecedent, to_node)),
                FlowNode::Loop { .. } => true,
                FlowNode::Call { expr, antecedent } => {
                    if self.call_expr_returns_never(file, *expr) {
                        false
                    } else {
                        self.exists_flow_path(cfg, file, *antecedent, to_node)
                    }
                }
                _ => false,
            }
        }
    }

    #[expect(clippy::option_option)]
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
        if self.cx.flow_node_in_progress.is_empty()
            && (self.cx.active_params.is_empty() || !ty.is_unknown())
        {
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
        if !self.cx.flow_node_in_progress.is_empty() {
            return source_ty;
        }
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
            ExecutionScopeId::Def(def_stmt) => {
                if let Stmt::Def { stmts, .. } = &mod_info[def_stmt] {
                    stmts
                } else {
                    self.cx.active_container_refinements.remove(&key);
                    self.cx.type_of_expr.remove(&key);
                    return source_ty;
                }
            }
            ExecutionScopeId::Comp(_) | ExecutionScopeId::Lambda(_) => {
                self.cx.active_container_refinements.remove(&key);
                self.cx.type_of_expr.remove(&key);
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
        self.cx.type_of_expr.remove(&key);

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

    fn get_common_type(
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

    fn add_expr_diagnostic_warning<T: Into<String>>(
        &mut self,
        file: File,
        expr: ExprId,
        tags: Option<Vec<DiagnosticTag>>,
        message: T,
    ) {
        self.add_expr_diagnostic_with_severity(file, expr, Severity::Warning, tags, message);
    }

    fn add_expr_diagnostic_error<T: Into<String>>(&mut self, file: File, expr: ExprId, message: T) {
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

    fn infer_func_call_ret_ty(&mut self, def: &FunctionDef, slots: &Slots, arg_tys: &[Ty]) -> Ty {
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
        if let Some(cached) = self.cx.specialized_func_ret_ty.get(&cache_key) {
            return cached.clone();
        }

        let mut child_cx = crate::typeck::InferenceContext {
            resolved_load_stmts: self.cx.resolved_load_stmts.clone(),
            type_of_load_item: self.cx.type_of_load_item.clone(),
            active_func_ret_ty: self.cx.active_func_ret_ty.clone(),
            specialized_func_ret_ty: self.cx.specialized_func_ret_ty.clone(),
            specialization_depth: self.cx.specialization_depth + 1,
            ..Default::default()
        };
        for (_, param_id, arg_ty) in &bound_params {
            let key = FileParamId::new(def_file, *param_id);
            child_cx.type_of_param.insert(key, arg_ty.clone());
            child_cx.specialized_params.push(key);
        }

        let mut child_tcx = TyContext {
            db: self.db,
            cx: &mut child_cx,
            intrinsics: self.intrinsics,
            shared_state: Arc::clone(&self.shared_state),
        };
        let specialized = child_tcx.infer_func_ret_ty(def);
        self.cx
            .specialized_func_ret_ty
            .extend(child_cx.specialized_func_ret_ty);

        let result = if specialized.is_unknown()
            || (matches!(specialized.kind(), TyKind::Never)
                && !matches!(base_ret_ty.kind(), TyKind::Never))
        {
            base_ret_ty
        } else {
            specialized
        };
        self.cx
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
                    // Return inference also visits imported macros. Use the same
                    // bounded proof as flow analysis for their statement calls.
                    let never = if file.is_external(self.db) {
                        self.call_expr_returns_never(file, *expr)
                    } else {
                        matches!(self.infer_expr(file, *expr).kind(), TyKind::Never)
                    };
                    if never {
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

            if !has_explicit_type_ref
                && self.shared_state.options.infer_ctx_attributes
                && let Some(ty) = self.infer_param_from_rule_usage(file, param)
            {
                if !nested {
                    self.cx.type_of_param.insert(key, ty.clone());
                }
                return ty;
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
                    name,
                    type_ref,
                    doc_type_ref,
                    ..
                } => {
                    if let Some(type_ref) = type_ref.as_ref() {
                        let inner = self.lower_param_type_ref(file, param, type_ref, usage);
                        let ty = Ty::dict(self.string_ty(), inner, None);
                        if !nested {
                            self.cx.type_of_param.insert(key, ty.clone());
                        }
                        return ty;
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
                        if !nested {
                            self.cx.type_of_param.insert(key, ty.clone());
                        }
                        return ty;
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
                1 => Some(TyKind::Struct(None).intern()),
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
                if let Some(loaded_file) = self.resolve_load_stmt(file, *load_stmt) {
                    // Check for potential circular imports, including importing the current file.
                    if file == loaded_file {
                        self.add_diagnostic_for_range(
                            file,
                            Severity::Warning,
                            range(),
                            None,
                            "Cannot load the current file",
                        );
                        self.unknown_ty()
                    } else if self
                        .cx
                        .load_resolution_stack
                        .iter()
                        .any(|(entry_file, _)| loaded_file == *entry_file)
                    {
                        let mut message = String::from("Detected circular import\n");
                        for (_, load_stmt) in &self.cx.load_resolution_stack {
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
                            );
                        }

                        // Also add the current (importing) file.
                        self.add_diagnostic_for_range(
                            file,
                            Severity::Warning,
                            load_stmt.ptr(db).text_range(),
                            None,
                            message,
                        );

                        self.unknown_ty()
                    } else {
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
                    }
                } else {
                    self.unknown_ty()
                }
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
        let res = match self.db.load_file(module, file.id(self.db)) {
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
                            if (saw_keyword || saw_unpacked_dict) && index == active_arg {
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

    fn infer_dict_method_ret_ty(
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

    fn infer_kwargs_dict_param(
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

    fn validate_unpacked_dict_arg(&mut self, file: File, expr: ExprId, arg_ty: &Ty) {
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

    fn validate_kwargs_dict_keyword_slot(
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

    fn validate_kwargs_dict_slot_provider(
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

    fn validate_unpacked_dict_extra_keys(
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

    fn expected_strict_forwarded_kwarg_ty(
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
                        .map(|(_, a)| a.expected_ty(db)),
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
        (!matched.is_empty()).then(|| Ty::union(matched.into_iter()))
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

fn with_attr_source(ty: Ty, source: InFile<SyntaxNodePtr>) -> Ty {
    match ty.kind() {
        TyKind::Attribute(Some(attr)) => {
            let mut attr = attr.clone();
            attr.source = Some(source);
            TyKind::Attribute(Some(attr)).intern()
        }
        TyKind::Union(tys)
            if tys
                .iter()
                .any(|t| matches!(t.kind(), TyKind::Attribute(Some(_)))) =>
        {
            Ty::union(tys.iter().map(|t| match t.kind() {
                TyKind::Attribute(Some(attr)) => {
                    let mut attr = attr.clone();
                    attr.source = Some(source);
                    TyKind::Attribute(Some(attr)).intern()
                }
                _ => t.clone(),
            }))
        }
        _ => ty,
    }
}

fn keyword_arg_name_ptr(
    db: &dyn crate::Db,
    file: File,
    expr: ExprId,
) -> Option<InFile<SyntaxNodePtr>> {
    let ptr = source_map(db, file).expr_map_back.get(&expr)?;
    let node = ptr
        .syntax_node_ptr()
        .try_to_node(&parse(db, file).syntax(db))?;
    let kw_arg = ast::KeywordArgument::cast(node.parent()?)?;
    let name = kw_arg.name()?;
    Some(InFile {
        file,
        value: SyntaxNodePtr::new(name.syntax()),
    })
}

fn try_eval_dict_merge_call(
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
    let stmt = def.stmt()?;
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

fn merge_dict_literals(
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

struct ForwardedKwargsCall {
    callee: ExprId,
    explicit_kws: SmallVec<[Name; 4]>,
}

struct KwargsBodyKeys {
    accessed_keys: FxHashSet<Name>,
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

fn collect_kwargs_forwarding_calls(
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

fn collect_kwargs_body_keys(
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

fn is_concrete_ty(ty: &Ty) -> bool {
    !ty.is_unknown() && !ty.is_any()
}

fn merge_inferred_param_ty(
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

fn ty_contains_unknown_or_any(ty: &Ty) -> bool {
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

fn ty_contains_unknown_any_or_union(ty: &Ty) -> bool {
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
