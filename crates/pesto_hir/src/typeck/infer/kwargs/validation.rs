//! Validate unpacked arguments and check keywords against forwarded parameter types.

use pesto_common::File;
use pesto_common::InFile;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::KwargsBody;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Param;
use crate::def::StmtId;
use crate::def::scope::FunctionDef;
use crate::display::DisplayWithDb;
use crate::module;
use crate::typeck::Attribute;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::builtins::BuiltinFunctionParam;
use crate::typeck::infer::parameters::is_concrete_ty;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::resolve_builtin_type_ref;
use crate::typeck::resolve_type_ref;

impl TyContext<'_> {
    pub(in crate::typeck::infer) fn validate_unpacked_dict_arg(
        &mut self,
        file: File,
        expr: ExprId,
        arg_ty: &Ty,
    ) {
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

    pub(in crate::typeck::infer) fn validate_kwargs_dict_keyword_slot(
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

    pub(in crate::typeck::infer) fn validate_kwargs_dict_slot_provider(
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

    pub(in crate::typeck::infer) fn validate_unpacked_dict_extra_keys(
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

    /// At a rule call, None selects an optional attribute's default. Keep
    /// that convention out of the attribute's resolved type and ordinary
    /// function arguments, including parameters inferred from forwarding.
    pub(in crate::typeck::infer) fn rule_argument_ty(&self, attr: &Attribute) -> Ty {
        let expected = attr.expected_ty(self.db);
        if self.shared_state.options.preview_diagnostics && !attr.mandatory {
            Ty::union([expected, self.none_ty()].into_iter())
        } else {
            expected
        }
    }

    pub(in crate::typeck::infer) fn expected_strict_forwarded_kwarg_ty(
        &mut self,
        def: &FunctionDef,
        kw_name: &Name,
        depth: usize,
        visited_stmts: &mut FxHashSet<InFile<StmtId>>,
    ) -> Option<Ty> {
        let db = self.db;
        let (callee_file, body) = KwargsBody::for_callee(db, def, depth, visited_stmts)?;
        let body_keys = body.keys(db);
        if body_keys.mutated_keys.contains(kw_name) {
            return None;
        }
        let mut matched: SmallVec<[Ty; 2]> = SmallVec::new();
        for call in body.forwarding_calls() {
            if call.explicit_kws.contains(kw_name) {
                continue;
            }
            let inner_ty = self.infer_expr(callee_file, call.callee);
            let strict_ty =
                match inner_ty.kind() {
                    TyKind::Rule(rule) => rule
                        .attrs(db)
                        .find(|(n, _)| *n == kw_name)
                        .map(|(_, attr)| self.rule_argument_ty(attr)),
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
                                    let (ty, _) = resolve_type_ref(self, tr, inner_def.stmt(db));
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
        // A wrapper may forward the same keyword to both a rule and a
        // typed function. A default on one destination only applies there.
        let requires_value = self.shared_state.options.preview_diagnostics
            && matched.len() > 1
            && matched
                .iter()
                .any(|ty| !assign_tys(db, &self.none_ty(), ty));
        (!matched.is_empty()).then(|| {
            let expected = Ty::union(matched.into_iter());
            if requires_value {
                expected.unwrap_optional().unwrap_or(expected)
            } else {
                expected
            }
        })
    }
}
