//! Parameter evidence from declarations, usage, callers and rule bindings. Active
//! parameters break recursive evidence chains.

use std::sync::Arc;

pub(super) use merge::concrete_candidates;
pub(super) use merge::is_concrete_ty;
pub(super) use merge::merge_inferred_param_ty;
use merge::needs_outer_fallback;
use merge::refine_inner_with_outer;
pub(super) use merge::ty_contains_unknown_any_or_union;
pub(super) use merge::ty_contains_unknown_or_any;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::Severity;
use rustc_hash::FxHashSet;
pub(super) use usage::infer_param_from_add_operand;
pub(super) use usage::infer_param_from_binary_op;
pub(super) use usage::is_name_expr;

use super::kwargs::KwargsBody;
use super::kwargs::MAX_FORWARDING_DEPTH;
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
use crate::def::scope::ParameterDef;
use crate::def::scope::ScopeDef;
use crate::def::scope::ScopeHirId;
use crate::module;
use crate::source_map;
use crate::typeck::FileParamId;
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

mod merge;
mod usage;

impl TyContext<'_> {
    pub(crate) fn infer_param(&mut self, file: File, param: ParamId) -> Ty {
        let key = FileParamId::new(file, param);
        if let Some(ty) = self.cx.memo.file(file).type_of_param.get(&param) {
            return ty.clone();
        }
        if self.cx.active_params.contains(&key) {
            return self.unknown_ty();
        }
        let nested = !self.cx.active_params.is_empty();
        let mut evidence = ParamEvidence::default();
        let finish = |tcx: &mut Self, ty: Ty, evidence: ParamEvidence| {
            if !nested {
                let memo = tcx.cx.memo.file_mut(file);
                memo.type_of_param.insert(param, ty.clone());
                memo.param_evidence.insert(param, evidence);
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

                    let infer_from_usage = (stardoc_ty.is_none() || stardoc_needs_refinement)
                        && !param_name.is_missing();
                    let body_tys = if infer_from_usage {
                        self.param_body_tys(
                            file,
                            module,
                            param,
                            &param_name,
                            def_stmt,
                            has_none_default,
                        )
                    } else {
                        Vec::new()
                    };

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
                        stardoc_ty,
                        default_ty,
                        has_none_default,
                        body_tys,
                    );

                    let final_ty = if infer_from_usage
                        && needs_outer_fallback(self.db, &inner_ty)
                        && let (Some(stmt_id), Some(p_idx)) = (def_stmt, param_idx)
                    {
                        let (outer_tys, caller_passed_none) =
                            self.collect_caller_arg_tys(file, module, stmt_id, p_idx, &param_name);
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
            "append" | "insert" => {
                // insert(index, value) and append(value) constrain the same element type.
                let index = usize::from(method == "insert");
                let elem_ty = args
                    .get(index)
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
                if depth >= MAX_FORWARDING_DEPTH {
                    return None;
                }
                let ParamArgKey::Keyword(kw) = arg_key else {
                    return None;
                };
                let stmt = callee_def.stmt(db)?;
                if !visited_stmts.insert(stmt) {
                    return None;
                }
                let kw_name = params.iter().find_map(|p| match &callee_mod[*p] {
                    Param::KwargsDict { name, .. } if !name.is_missing() => Some(name.clone()),
                    _ => None,
                })?;
                if let Stmt::Def { stmts, .. } = &callee_mod[stmt.value] {
                    let body = KwargsBody::new(callee_mod, stmts, &kw_name);
                    let body_keys = body.keys(self.db);
                    for call in body.forwarding_calls() {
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
        let params = func.params(self.db);
        let is_keyword_only = params
            .iter()
            .take(param_idx)
            .any(|pid| !matches!(module[*pid], Param::Simple { .. }));

        let mut arg_exprs = Vec::new();
        self.for_each_caller(file, module, def_stmt_id, |args| {
            let mut allow_positional = !is_keyword_only;
            let mut positional = 0;
            for arg in args {
                match arg {
                    Argument::Simple { expr } => {
                        if allow_positional && positional == param_idx {
                            arg_exprs.push(*expr);
                        }
                        positional += 1;
                    }
                    Argument::Keyword { name, expr } => {
                        allow_positional = false;
                        if name == param_name {
                            arg_exprs.push(*expr);
                        }
                    }
                    Argument::UnpackedList { .. } | Argument::UnpackedDict { .. } => {
                        allow_positional = false;
                    }
                }
            }
        });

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

#[cfg(test)]
mod tests {
    use pesto_common::Db as _;

    use crate::Fixture;
    use crate::def::Stmt;
    use crate::module;
    use crate::test_database::TestDatabaseBuilder;
    use crate::typeck::Ty;
    use crate::typeck::TyKind;

    #[test]
    fn caller_evidence_skips_recursion_and_shadowing_and_tracks_nested_calls() {
        let mut db = TestDatabaseBuilder::default().build();
        let (_, file) = Fixture::from_single_file(
            &mut db,
            r#"
def collect(value, *, mode, **kwargs):
    collect(False, mode=1, recursive="skip")

def shadow(collect):
    collect(False, mode=1, shadowed="skip")

def callers(flag):
    if flag:
        result = collect(1, mode="a", first=True)
    elif collect(value=2, mode="b", second=False):
        return [collect(3, mode="c", third=True)]
    else:
        for item in collect(4, mode="d", fourth=False):
            collect(5, mode="e", **{"extra": True})
"#,
        );
        let file = db.get_file(file).unwrap();
        for _ in 0..2 {
            db.gcx.with_tcx(&db, |tcx| {
                let module = module(tcx.db, file);
                let Stmt::Def { func, .. } = &module[module.top_level[0]] else {
                    unreachable!()
                };
                let param = |name| {
                    *func
                        .params(tcx.db)
                        .iter()
                        .find(|id| module[**id].name().as_str() == name)
                        .unwrap()
                };
                assert_eq!(tcx.infer_param(file, param("value")), Ty::int());
                assert_eq!(tcx.infer_param(file, param("mode")), Ty::string());
                let kwargs = tcx.infer_param(file, param("kwargs"));
                let TyKind::Dict(_, value, Some(literal)) = kwargs.kind() else {
                    panic!("expected caller keys, got {kwargs:?}")
                };
                assert_eq!(*value, Ty::bool());
                let keys: Vec<_> = literal
                    .known_keys
                    .iter()
                    .map(|(key, _)| key.value(tcx.db).as_ref())
                    .collect();
                assert_eq!(keys, ["first", "second", "third", "fourth", "extra"]);
            });
        }
    }
}
