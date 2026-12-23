//! Follow forwarded dictionaries for type inference, signatures and attribute definitions.

use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::KwargsBody;
use super::KwargsEvidence;
use super::MAX_FORWARDING_DEPTH;
use super::insert_known_key;
use crate::Name;
use crate::def::Param;
use crate::def::Stmt;
use crate::def::StmtId;
use crate::def::scope::FunctionDef;
use crate::module;
use crate::source_map;
use crate::typeck::Provider;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::builtins::BuiltinFunctionParam;
use crate::typeck::infer::parameters::is_concrete_ty;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::resolve_builtin_type_ref;
use crate::typeck::resolve_builtin_type_ref_opt;

impl TyContext<'_> {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn collect_forwarded_kwargs_info(
        &mut self,
        callee_ty: &Ty,
        own_param_names: &FxHashSet<Name>,
        explicit_kws: &[Name],
        accessed_keys: &FxHashSet<Name>,
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
        evidence: &mut KwargsEvidence,
    ) {
        let should_skip = |name: &Name| {
            own_param_names.contains(name)
                || (explicit_kws.contains(name) && !accessed_keys.contains(name))
        };
        let db = self.db;
        match callee_ty.kind() {
            TyKind::Rule(rule) => {
                evidence.heterogeneous = true;
                for (name, attr) in rule.attrs(db) {
                    if !should_skip(name) {
                        insert_known_key(
                            db,
                            &mut evidence.known_keys,
                            name.as_str(),
                            attr.expected_ty(db),
                        );
                    }
                }
            }
            TyKind::Macro(makro) => {
                evidence.heterogeneous = true;
                for (name, attr) in makro.attrs() {
                    if !should_skip(name) {
                        insert_known_key(
                            db,
                            &mut evidence.known_keys,
                            name.as_str(),
                            attr.expected_ty(db),
                        );
                    }
                }
            }
            TyKind::Tag(tag) => {
                evidence.heterogeneous = true;
                for data in tag.attrs.iter().flat_map(|a| a.iter()) {
                    if !should_skip(&data.name) {
                        insert_known_key(
                            db,
                            &mut evidence.known_keys,
                            data.name.as_str(),
                            data.attr.expected_ty(db),
                        );
                    }
                }
            }
            TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                evidence.heterogeneous = true;
                match provider {
                    Provider::Builtin(bp) => {
                        for p in bp.params(db) {
                            let name = p.name();
                            if !name.is_missing() && !should_skip(&name) {
                                let ty = resolve_builtin_type_ref_opt(db, p.type_ref());
                                insert_known_key(db, &mut evidence.known_keys, name.as_str(), ty);
                            }
                        }
                    }
                    Provider::Custom(cp) => {
                        if let Some(fields) = &cp.fields {
                            for field in &fields.fields {
                                if !field.name.is_missing() && !should_skip(&field.name) {
                                    insert_known_key(
                                        db,
                                        &mut evidence.known_keys,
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
                                insert_known_key(
                                    db,
                                    &mut evidence.known_keys,
                                    name.as_str(),
                                    ty.clone(),
                                );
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
                                evidence.values.push(ty);
                            }
                        }
                        BuiltinFunctionParam::ArgsList { .. } => {}
                    }
                }
                if distinct_tys.len() > 1 {
                    evidence.heterogeneous = true;
                } else if let Some(ty) = distinct_tys.into_iter().next() {
                    evidence.values.push(ty);
                }
            }
            TyKind::IntrinsicFunction(ifn, subst) => {
                for p in ifn.params(db) {
                    if let IntrinsicFunctionParam::Keyword { name, ty, .. } = p
                        && !should_skip(name)
                    {
                        let ty = ty.substitute(&subst.args).widen();
                        insert_known_key(db, &mut evidence.known_keys, name.as_str(), ty);
                    }
                }
            }
            TyKind::Function(callee_def) => {
                if depth >= MAX_FORWARDING_DEPTH {
                    return;
                }
                let Some(stmt) = callee_def.stmt(db) else {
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
                                insert_known_key(
                                    db,
                                    &mut evidence.known_keys,
                                    name.as_str(),
                                    ty.clone(),
                                );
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
                                        evidence.values.push(v.widen());
                                    }
                                    if let Some(lit) = lit {
                                        for (k, kv) in &lit.known_keys {
                                            let kn = Name::from_str(k.value(db));
                                            if !should_skip(&kn) {
                                                insert_known_key(
                                                    db,
                                                    &mut evidence.known_keys,
                                                    k.value(db),
                                                    kv.clone(),
                                                );
                                            }
                                        }
                                    }
                                }
                                if let Stmt::Def { stmts, .. } = &callee_mod[stmt.value] {
                                    for ic in
                                        KwargsBody::new(callee_mod, stmts, name).forwarding_calls()
                                    {
                                        if self.expr_references_active_param(
                                            callee_file,
                                            callee_mod,
                                            ic.callee,
                                        ) {
                                            continue;
                                        }
                                        let ic_ty = self.infer_expr(callee_file, ic.callee);
                                        let merged_explicit = ic.explicit_with(explicit_kws);
                                        self.collect_forwarded_kwargs_info(
                                            &ic_ty,
                                            own_param_names,
                                            &merged_explicit,
                                            accessed_keys,
                                            depth + 1,
                                            visited_stmts,
                                            evidence,
                                        );
                                    }
                                }
                            }
                        }
                        Param::ArgsList { .. } => {}
                    }
                }
                if distinct_tys.len() > 1 {
                    evidence.heterogeneous = true;
                } else if let Some(ty) = distinct_tys.into_iter().next() {
                    evidence.values.push(ty);
                }
            }
            _ => {}
        }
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
        let db = self.db;
        let Some((file, body)) = KwargsBody::for_callee(db, def, depth, visited_stmts) else {
            return;
        };
        let body_keys = body.keys(db);
        for call in body.forwarding_calls() {
            let inner_ty = self.infer_expr(file, call.callee);
            let merged_explicit = call.explicit_with(parent_explicit_kws);
            // A wrapper can consume a keyword before passing the rest on.
            // Terminal callees see the accumulated exclusions from every wrapper.
            let excluded = if matches!(inner_ty.kind(), TyKind::Function(_)) {
                &call.explicit_kws
            } else {
                &merged_explicit
            };
            for (param, ty) in self.collect_params_with_tcx(&inner_ty) {
                if param.is_args_list(db)
                    || param.is_kwargs_dict(db)
                    || param.is_positional_only(db)
                {
                    continue;
                }
                let Some(name) = param.name(db).filter(|n| !n.is_missing()) else {
                    continue;
                };
                if excluded.contains(&name) && !body_keys.accessed_keys.contains(&name) {
                    continue;
                }
                if seen_names.insert(name) {
                    out.push((param, ty));
                }
            }
            if let TyKind::Function(inner_def) = inner_ty.kind() {
                self.collect_forwarded_kwargs_params(
                    inner_def,
                    &merged_explicit,
                    depth + 1,
                    visited_stmts,
                    seen_names,
                    out,
                );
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
        let db = self.db;
        let Some((file, body)) = KwargsBody::for_callee(db, def, depth, visited_stmts) else {
            return;
        };
        for call in body.forwarding_calls() {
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
}
