//! Resolve references over the lowered flow graph. Loop convergence uses provisional values
//! local to this query.

use either::Either;
use pesto_common::File;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::ArithOp;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::BinaryOp;
use rustc_hash::FxHashMap;

use crate::Name;
use crate::def::ExprId;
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
use crate::typeck::Substitution;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::resolve_builtin_type_ref;

mod narrowing;

#[cfg(test)]
mod tests;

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
                            self.cx
                                .memo
                                .file_mut(*def_file)
                                .definition_is_used
                                .insert(Either::Left(*def_expr), true);
                        }
                        continue;
                    }
                    let ty = match def.def {
                        ScopeDef::Variable(VariableDef { file, expr, source }) => {
                            if (def_execution_scope != ExecutionScopeId::Module
                                || name.as_str().starts_with('_'))
                                && let ScopeHirId::Expr(usage_expr) = hir_id
                                && usage_expr != *expr
                            {
                                self.cx
                                    .memo
                                    .file_mut(*file)
                                    .definition_is_used
                                    .insert(Either::Left(*expr), true);
                            }

                            if self.shared_state.options.use_code_flow_analysis {
                                var_defs.push((file, *expr, *source));
                                continue;
                            }
                            self.infer_assign(*file, *expr, *source, None, def_execution_scope)
                        }
                        ScopeDef::Function(def) => {
                            if let Some(stmt) = def.stmt(self.db) {
                                self.cx
                                    .memo
                                    .file_mut(stmt.file)
                                    .definition_is_used
                                    .insert(Either::Right(stmt.value), true);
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
                        return self.cx.memo.file(file).type_of_expr.get(expr).cloned();
                    }

                    let transient_ty = self.infer_source_expr_assign(
                        file,
                        *source,
                        None,
                        execution_scope,
                        Some(*expr),
                    );
                    let rhs_ty = transient_ty
                        .or_else(|| self.cx.memo.file(file).type_of_expr.get(expr).cloned())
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
                    self.narrow_ty_by_condition(
                        module(self.db, file),
                        name,
                        &base_ty,
                        *expr,
                        *is_true,
                    )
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
            .file(file)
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
        self.cx.memo.file_mut(file).flow_node_type_cache.insert(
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
