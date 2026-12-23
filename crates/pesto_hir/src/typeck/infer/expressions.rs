//! Infer syntax and calls in the current file. Provisional flow and parameter results must
//! not escape their active evaluation.

use std::sync::Arc;

use pesto_common::DiagnosticTag;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::Severity;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::SyntaxNodePtr;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::containers::try_eval_dict_merge_call;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Literal;
use crate::def::scope::FunctionDef;
use crate::display::DisplayWithDb;
use crate::module;
use crate::source_map;
use crate::typeck::DictLiteral;
use crate::typeck::FileExprId;
use crate::typeck::Protocol;
use crate::typeck::Provider;
use crate::typeck::RuleKind;
use crate::typeck::Struct;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::assign_tys;
use crate::typeck::builtins::builtin_types;
use crate::typeck::builtins::common_attributes_query;
use crate::typeck::call::Slot;
use crate::typeck::call::SlotProvider;
use crate::typeck::call::Slots;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::resolve_builtin_type_ref;
use crate::typeck::resolve_type_ref;
use crate::typeck::resolve_type_ref_opt;

impl TyContext<'_> {
    fn checked_receiver(&mut self, file: File, expr: ExprId, receiver: Ty, operation: &str) -> Ty {
        let Some(non_none) = receiver.unwrap_optional() else {
            return receiver;
        };
        if !self.shared_state.options.preview_diagnostics {
            return non_none;
        }
        // Suppress follow-on errors from the same access chain. After a
        // guard, the receiver no longer contains None and remains precise.
        self.add_expr_diagnostic_warning_ty(
            file,
            expr,
            format!("Cannot {operation} because the receiver may be None"),
        )
    }

    pub(crate) fn infer_expr(&mut self, file: File, expr: ExprId) -> Ty {
        if let Some(ty) = self
            .cx
            .memo
            .type_of_expr
            .get(&FileExprId::new(file, expr))
            .cloned()
        {
            self.cx.stats.expr_hits += 1;
            return ty;
        }
        self.cx.stats.expr_misses += 1;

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
                if field.is_missing() {
                    return self.unknown_ty();
                }
                let receiver_ty =
                    self.checked_receiver(file, expr, raw_receiver_ty, "access a field");
                match receiver_ty.kind() {
                    TyKind::Unknown | TyKind::Unbound | TyKind::Any => self.unknown_ty(),
                    _ => {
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
                                    TyKind::Struct(Some(s @ Struct::FieldSignature { .. })) => {
                                        return s.field_fallback(field);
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
                let lhs_ty = self.checked_receiver(file, expr, raw_lhs_ty, "index this value");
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
                            if let Slot::Keyword { provider, .. } = slot {
                                match provider {
                                    SlotProvider::Single(expr, index) => {
                                        let expected_ty = self.rule_argument_ty(attr);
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
                                            &self.rule_argument_ty(attr),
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
                    TyKind::Provider(provider) => provider.instantiate(args, &arg_tys, false),
                    TyKind::ProviderRawConstructor(_, provider) => {
                        provider.instantiate(args, &arg_tys, true)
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
                    // An optional integer is a valid bound. In strict mode
                    // each arm may match a different allowed alternative.
                    let valid = if self.shared_state.options.preview_diagnostics {
                        assign_tys(
                            db,
                            &ty,
                            &Ty::union([self.int_ty(), self.none_ty()].into_iter()),
                        )
                    } else {
                        assign_tys(db, &ty, &self.int_ty()) || assign_tys(db, &ty, &self.none_ty())
                    };
                    if !valid {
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

    pub(super) fn set_expr_type(&mut self, file: File, expr: ExprId, ty: Ty) -> Ty {
        if self.cx.flow_node_in_progress.is_empty()
            && (self.cx.active_params.is_empty() || !ty.is_unknown())
        {
            self.cx
                .memo
                .type_of_expr
                .insert(FileExprId::new(file, expr), ty.clone());
        }
        ty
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
pub(super) fn with_attr_source(ty: Ty, source: InFile<SyntaxNodePtr>) -> Ty {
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

pub(super) fn keyword_arg_name_ptr(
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
