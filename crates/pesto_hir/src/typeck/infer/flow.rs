//! Resolve references over the lowered flow graph. Loop convergence uses provisional values
//! local to this query.

use either::Either;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::ArithOp;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::CmpOp;
use pesto_syntax::ast::LogicOp;
use pesto_syntax::ast::MemberOp;
use pesto_syntax::ast::UnaryOp;
use rustc_hash::FxHashMap;

use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Literal;
use crate::def::codeflow::CodeFlowGraph;
use crate::def::codeflow::FlowNode;
use crate::def::codeflow::FlowNodeId;
use crate::def::codeflow::code_flow_graph;
use crate::def::resolver::Resolver;
use crate::def::scope::ExecutionScopeId;
use crate::def::scope::LoadItemDef;
use crate::def::scope::ParameterDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::def::scope::VariableDef;
use crate::module;
use crate::source_map;
use crate::typeck::CodeFlowCacheKey;
use crate::typeck::FileExprId;
use crate::typeck::Protocol;
use crate::typeck::Provider;
use crate::typeck::RuleKind;
use crate::typeck::Substitution;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::builtins::builtin_types;
use crate::typeck::resolve_builtin_type_ref;

#[derive(Clone, Copy)]
struct FlowReference<'a> {
    cfg: &'a CodeFlowGraph,
    file: File,
    execution_scope: ExecutionScopeId,
    name: &'a Name,
    start_ty: &'a Ty,
}
impl TyContext<'_> {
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
                            self.cx.memo.definition_is_used.insert(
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
                                    self.cx.memo.definition_is_used.insert(key, true);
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
                                self.cx.memo.definition_is_used.insert(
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
                            .memo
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
                                .memo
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

    pub(super) fn call_expr_returns_never(&mut self, file: File, expr: ExprId) -> bool {
        #[cfg(test)]
        crate::typeck::tests::record_termination_visit();
        crate::typeck::termination::returns_never(self, file, expr)
    }

    pub(super) fn strip_falsy_ty(&self, ty: &Ty) -> Ty {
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

    pub(super) fn unwrap_paren_expr(file_module: &crate::def::Module, mut expr: ExprId) -> ExprId {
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

    pub(super) fn exists_flow_path(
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
            .memo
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
        self.cx.memo.flow_node_type_cache.insert(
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
