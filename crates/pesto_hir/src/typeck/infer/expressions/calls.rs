//! Call dispatch, argument validation and signature help.

use pesto_common::DiagnosticTag;
use pesto_common::File;
use pesto_common::Severity;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::keyword_arg_name_ptr;
use super::with_attr_source;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::scope::FunctionDef;
use crate::display::DisplayWithDb;
use crate::module;
use crate::typeck::Attribute;
use crate::typeck::Protocol;
use crate::typeck::Substitution;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::builtins::BuiltinFunction;
use crate::typeck::call::Slot;
use crate::typeck::call::SlotProvider;
use crate::typeck::call::Slots;
use crate::typeck::infer::containers::try_eval_dict_merge_call;
use crate::typeck::intrinsics::IntrinsicFunction;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::resolve_type_ref;
use crate::typeck::resolve_type_ref_opt;

/// Keep each supplied argument paired by position with its inferred type.
/// Infer the callee and all arguments before assigning slots or checking types.
struct Call<'a> {
    file: File,
    expr: ExprId,
    args: &'a [Argument],
    arg_tys: Vec<Ty>,
}

impl TyContext<'_> {
    pub(super) fn infer_call(
        &mut self,
        file: File,
        expr: ExprId,
        callee: ExprId,
        args: &[Argument],
    ) -> Ty {
        let db = self.db;
        let callee_ty = self.infer_expr(file, callee);
        self.record_dispatch(file, expr, &callee_ty);
        let call = Call {
            file,
            expr,
            args,
            arg_tys: self.infer_argument_types(file, args),
        };
        match callee_ty.kind() {
            TyKind::Function(def) => self.infer_function_call(&call, def),
            TyKind::IntrinsicFunction(func, subst) => {
                self.infer_intrinsic_call(&call, callee, *func, subst)
            }
            TyKind::BuiltinFunction(func) => self.infer_builtin_call(&call, *func),
            TyKind::Rule(rule) => {
                let mut slots = Slots::from_rule(db, rule);
                slots.assign_args(args, None);
                self.check_attributes(&call, slots, rule.attrs(db), true)
            }
            TyKind::Provider(provider) => provider.instantiate(args, &call.arg_tys, false),
            TyKind::ProviderRawConstructor(_, provider) => {
                provider.instantiate(args, &call.arg_tys, true)
            }
            TyKind::Tag(tag) => {
                let mut slots = Slots::from_tag_class(tag);
                slots.assign_args(args, None);
                let attrs = tag
                    .attrs
                    .iter()
                    .flat_map(|attrs| attrs.iter())
                    .map(|data| (&data.name, &data.attr));
                self.check_attributes(&call, slots, attrs, false)
            }
            TyKind::Macro(makro) => {
                let mut slots = Slots::from_macro(makro);
                slots.assign_args(args, None);
                for arg in args {
                    if let Argument::Keyword { name, expr } = arg
                        && makro.disallowed_attrs().any(|n| n == name)
                    {
                        self.add_expr_diagnostic_error(
                            file,
                            *expr,
                            format!("Cannot set attribute \"{}\"", name.as_str()),
                        );
                    }
                }
                self.check_attributes(&call, slots, makro.attrs(), false)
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

    fn infer_argument_types(&mut self, file: File, args: &[Argument]) -> Vec<Ty> {
        let mut saw_keyword = false;
        let mut saw_unpacked_dict = false;
        args.iter()
            .map(|arg| match arg {
                Argument::Simple { expr } | Argument::UnpackedList { expr } => {
                    let kind = if matches!(arg, Argument::Simple { .. }) {
                        "Positional"
                    } else {
                        "Unpacked iterable"
                    };
                    if saw_keyword {
                        self.add_expr_diagnostic_error(
                            file,
                            *expr,
                            format!("{kind} argument cannot follow keyword arguments"),
                        );
                    }
                    if saw_unpacked_dict {
                        self.add_expr_diagnostic_error(
                            file,
                            *expr,
                            format!("{kind} argument cannot follow keyword argument unpacking"),
                        );
                    }
                    self.infer_expr(file, *expr)
                }
                Argument::Keyword { expr, .. } => {
                    saw_keyword = true;
                    self.infer_expr(file, *expr)
                }
                Argument::UnpackedDict { expr } => {
                    saw_unpacked_dict = true;
                    let ty = self.infer_expr(file, *expr);
                    self.validate_unpacked_dict_arg(file, *expr, &ty);
                    ty
                }
            })
            .collect()
    }

    fn check_attributes<'a>(
        &mut self,
        call: &Call<'_>,
        slots: Slots,
        attrs: impl Iterator<Item = (&'a Name, &'a Attribute)>,
        is_rule: bool,
    ) -> Ty {
        let mut missing = Vec::new();
        for ((name, attr), slot) in attrs.zip(slots.slots) {
            // Tag and macro types are resolved at declaration lookup. Rule types
            // also depend on preview settings and only apply to supplied values.
            let expected = (!is_rule).then(|| attr.expected_ty(self.db));
            let Slot::Keyword { provider, .. } = slot else {
                continue;
            };
            let expected = || expected.unwrap_or_else(|| self.rule_argument_ty(attr));
            match provider {
                SlotProvider::Single(expr, index) => {
                    self.check_argument_type(call.file, expr, &call.arg_tys[index], &expected());
                }
                SlotProvider::KwargsDict(expr, index) => {
                    self.validate_kwargs_dict_keyword_slot(
                        call.file,
                        expr,
                        name,
                        &call.arg_tys[index],
                        &expected(),
                    );
                }
                SlotProvider::Missing if attr.mandatory => missing.push(name),
                _ => {}
            }
        }
        self.report_missing(call, "attribute", missing);
        self.none_ty()
    }

    fn check_argument_type(
        &mut self,
        file: File,
        expr: ExprId,
        actual: &Ty,
        expected: &Ty,
    ) -> bool {
        if assign_tys(self.db, actual, expected) {
            return true;
        }
        self.add_expr_diagnostic_error(
            file,
            expr,
            format!(
                "Argument of type \"{}\" cannot be assigned to parameter of type \"{}\"",
                actual.display(self.db).alt(),
                expected.display(self.db).alt()
            ),
        );
        false
    }

    fn report_missing<'a>(
        &mut self,
        call: &Call<'_>,
        kind: &str,
        missing: impl IntoIterator<Item = &'a Name>,
    ) {
        let mut missing = missing.into_iter().peekable();
        if missing.peek().is_none() {
            return;
        }
        let mut message = format!("Argument missing for {kind}(s) ");
        for (i, name) in missing.enumerate() {
            if i > 0 {
                message.push_str(", ");
            }
            message.push('"');
            message.push_str(name.as_str());
            message.push('"');
        }
        self.add_expr_diagnostic_error(call.file, call.expr, message);
    }

    fn bind_arguments(&mut self, call: &Call<'_>, slots: &mut Slots) -> SmallVec<[Name; 8]> {
        for error in slots.assign_args(call.args, None).0 {
            self.add_expr_diagnostic_error(call.file, error.expr, error.message);
        }
        slots
            .slots
            .iter()
            .filter_map(|s| match s {
                Slot::Keyword { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    fn check_extra_keys(&mut self, call: &Call<'_>, slots: &Slots, names: &[Name]) {
        if !slots
            .slots
            .iter()
            .any(|s| matches!(s, Slot::KwargsDict { .. }))
        {
            self.validate_unpacked_dict_extra_keys(call.file, call.args, &call.arg_tys, names);
        }
    }

    // Missing arguments are diagnosed by the signature that owns the slot.
    // Forwarded keywords need an extra check only for unannotated **kwargs.
    fn check_provided_arguments(
        &mut self,
        call: &Call<'_>,
        slot: &Slot,
        expected: &Ty,
        names: &[Name],
        forwarded: Option<&FunctionDef>,
    ) {
        let file = call.file;
        match slot {
            Slot::Positional {
                provider: SlotProvider::Single(expr, index),
            }
            | Slot::Keyword {
                provider: SlotProvider::Single(expr, index),
                ..
            } => {
                self.check_argument_type(file, *expr, &call.arg_tys[*index], expected);
            }
            Slot::Keyword {
                name,
                provider: SlotProvider::KwargsDict(expr, index),
                ..
            } => {
                self.validate_kwargs_dict_keyword_slot(
                    file,
                    *expr,
                    name,
                    &call.arg_tys[*index],
                    expected,
                );
            }
            Slot::ArgsList { providers, .. } => {
                for provider in providers {
                    if let SlotProvider::Single(expr, index) = provider {
                        self.check_argument_type(file, *expr, &call.arg_tys[*index], expected);
                    }
                }
            }
            Slot::KwargsDict { providers } => {
                for provider in providers {
                    match provider {
                        SlotProvider::Single(expr, index) => {
                            let ty = &call.arg_tys[*index];
                            if self.check_argument_type(file, *expr, ty, expected)
                                && let Some(def) = forwarded
                                && let Argument::Keyword { name, .. } = &call.args[*index]
                                && !name.is_missing()
                                && let Some(strict) = self.expected_strict_forwarded_kwarg_ty(
                                    def,
                                    name,
                                    0,
                                    &mut FxHashSet::default(),
                                )
                            {
                                self.check_argument_type(file, *expr, ty, &strict);
                            }
                        }
                        SlotProvider::KwargsDict(expr, index) => {
                            self.validate_kwargs_dict_slot_provider(
                                file,
                                *expr,
                                &call.arg_tys[*index],
                                expected,
                                names,
                            );
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn infer_function_call(&mut self, call: &Call<'_>, def: &FunctionDef) -> Ty {
        let db = self.db;
        let module = module(db, def.func().file(db));
        let params = def.func().params(db).iter().copied();
        let mut slots: Slots = params
            .clone()
            .map(|param| module[param].clone())
            .collect::<Vec<_>>()[..]
            .into();

        let names = self.bind_arguments(call, &mut slots);
        let mut missing = Vec::new();
        let stmt = def.stmt(db);
        for (param, slot) in params.zip(&slots.slots) {
            let param = &module[param];
            let ty = resolve_type_ref_opt(self, param.type_ref(), stmt);
            if is_missing(slot) && !param.is_optional() && !param.name().is_missing() {
                missing.push(param.name());
            }
            let forwarded = param.type_ref().is_none().then_some(def);
            self.check_provided_arguments(call, slot, &ty, &names, forwarded);
        }
        self.check_extra_keys(call, &slots, &names);
        self.report_missing(call, "parameter", missing);
        try_eval_dict_merge_call(db, call.file, def, call.args, &call.arg_tys)
            .unwrap_or_else(|| self.infer_func_call_ret_ty(call.file, def, &slots, &call.arg_tys))
    }

    fn infer_builtin_call(&mut self, call: &Call<'_>, func: BuiltinFunction) -> Ty {
        let db = self.db;
        let params = func.params(db);
        let mut slots: Slots = params[..].into();
        let names = self.bind_arguments(call, &mut slots);
        let mut missing = Vec::new();
        for (param, slot) in params.iter().zip(&slots.slots) {
            let ty = resolve_type_ref_opt(self, param.type_ref(), None);
            if is_missing(slot) && param.is_mandatory() {
                let name = param.name();
                if !name.is_missing() {
                    missing.push(name);
                }
            }
            self.check_provided_arguments(call, slot, &ty, &names, None);
        }
        self.check_extra_keys(call, &slots, &names);
        self.report_missing(call, "parameter", &missing);
        func.maybe_unique_ret_type(
            self,
            call.file,
            call.expr,
            call.args.iter().zip(&call.arg_tys),
        )
        .unwrap_or_else(|| resolve_type_ref(self, func.ret_type_ref(db), None).0)
    }

    fn infer_intrinsic_call(
        &mut self,
        call: &Call<'_>,
        callee: ExprId,
        func: IntrinsicFunction,
        subst: &Substitution,
    ) -> Ty {
        let db = self.db;
        let params = func.params(db);
        let mut slots: Slots = params[..].into();
        let names = self.bind_arguments(call, &mut slots);
        for (param, slot) in params.iter().zip(&slots.slots) {
            let ty = match param {
                IntrinsicFunctionParam::Positional { ty, .. }
                | IntrinsicFunctionParam::Keyword { ty, .. }
                | IntrinsicFunctionParam::ArgsList { ty } => ty.clone(),
                IntrinsicFunctionParam::KwargsDict => self.any_ty(),
            }
            .substitute(&subst.args);
            if is_missing(slot) && !param.is_optional() {
                self.add_expr_diagnostic_error(
                    call.file,
                    call.expr,
                    format!(
                        "Missing expected argument of type \"{}\"",
                        ty.display(db).alt()
                    ),
                );
            }
            self.check_provided_arguments(call, slot, &ty, &names, None);
            if let Slot::Keyword {
                provider: SlotProvider::Single(expr, _),
                ..
            } = slot
                && let IntrinsicFunctionParam::Keyword {
                    name,
                    deprecated: true,
                    ..
                } = param
                && let Some(ptr) = keyword_arg_name_ptr(db, call.file, *expr)
            {
                self.add_diagnostic_for_range(
                    call.file,
                    Severity::Info,
                    ptr.value.text_range(),
                    Some(vec![DiagnosticTag::Deprecated]),
                    format!("Argument \"{}\" is deprecated", name.as_str()),
                );
            }
        }
        self.check_extra_keys(call, &slots, &names);
        let file = call.file;
        let args = call.args;
        let arg_tys = &call.arg_tys;
        let dict_method_ret = if let Expr::Dot {
            expr: receiver,
            field,
        } = &module(db, file)[callee]
        {
            let receiver_ty = self.infer_expr(file, *receiver);
            self.infer_dict_method_ret_ty(&receiver_ty, field.as_str(), args, arg_tys)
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
                        Argument::Keyword { expr, .. } => keyword_arg_name_ptr(db, file, *expr)
                            .map_or_else(|| ty.clone(), |src| with_attr_source(ty.clone(), src)),
                        _ => ty.clone(),
                    })
                    .collect();
                func.maybe_unique_ret_type(db, args.iter().zip(mapped_tys.iter()))
            })
            .or_else(|| func.maybe_unique_ret_type(db, args.iter().zip(arg_tys.iter())))
            .unwrap_or_else(|| func.ret_ty(db).substitute(&subst.args))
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
}

fn is_missing(slot: &Slot) -> bool {
    matches!(
        slot,
        Slot::Positional {
            provider: SlotProvider::Missing
        } | Slot::Keyword {
            provider: SlotProvider::Missing,
            ..
        }
    )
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
