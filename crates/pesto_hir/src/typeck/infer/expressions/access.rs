//! Infer field, index and slice accesses. The enclosing expression publishes the result.

use pesto_common::File;
use smallvec::SmallVec;

use crate::Name;
use crate::def::ExprId;
use crate::display::DisplayWithDb;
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
use crate::typeck::resolve_builtin_type_ref;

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

    pub(super) fn infer_field_access(
        &mut self,
        file: File,
        expr: ExprId,
        raw_receiver_ty: Ty,
        field: &Name,
    ) -> Ty {
        let db = self.db;
        let receiver_ty = self.checked_receiver(file, expr, raw_receiver_ty, "access a field");
        if matches!(
            receiver_ty.kind(),
            TyKind::Unknown | TyKind::Unbound | TyKind::Any
        ) {
            return self.unknown_ty();
        }
        if let Some(fields) = receiver_ty.fields(db) {
            let mut matching = fields.filter_map(|(f, ty)| (&f.name(db) == field).then_some(ty));
            if matches!(receiver_ty.kind(), TyKind::Union(_)) {
                let types: SmallVec<[Ty; 2]> = matching.collect();
                if !types.is_empty() {
                    return Ty::union(types.into_iter());
                }
            } else if let Some(ty) = matching.next() {
                return ty;
            }
        }

        match receiver_ty.kind() {
            TyKind::Struct(Some(s @ Struct::FieldSignature { .. })) => {
                return s.field_fallback(field);
            }
            TyKind::Struct(Some(Struct::RuleAttributes { rule_kind, attrs })) => {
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
                            attr.as_ref().map(|attr| attr.resolved_ty(db, rule_kind))
                        } else {
                            None
                        }
                    })
                    .or_else(|| {
                        common_attrs.iter().find_map(|(name, attr)| {
                            (name == field).then(|| attr.resolved_ty(db, rule_kind))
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
    }

    pub(super) fn infer_index(
        &mut self,
        file: File,
        expr: ExprId,
        lhs: ExprId,
        index: ExprId,
    ) -> Ty {
        let db = self.db;
        let raw_lhs_ty = self.infer_expr(file, lhs);
        let lhs_ty = self.checked_receiver(file, expr, raw_lhs_ty, "index this value");
        let index_ty = self.infer_expr(file, index);
        let int_ty = self.int_ty();
        let string_ty = self.string_ty();

        // Tuples, Lists, dictionaries, strings, byte literals, and range values, as
        // well as the `Indexable` and `SetIndexable` protocols, support indexing.
        let (target, value, name, per_key_ty) = match lhs_ty.kind() {
            TyKind::Tuple(Tuple::Variable(ty)) => (&int_ty, ty, "tuple", None),
            TyKind::Tuple(Tuple::Simple(tys)) => {
                return match index_ty.kind() {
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
                return match (kind, index_ty.kind()) {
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
            }
        };

        if assign_tys(db, &index_ty, target) {
            per_key_ty.unwrap_or_else(|| value.clone())
        } else {
            self.add_expr_diagnostic_warning_ty(
                file,
                lhs,
                format!(
                    "Cannot index {} with type \"{}\"",
                    name,
                    index_ty.display(db).alt()
                ),
            )
        }
    }

    pub(super) fn infer_slice(
        &mut self,
        file: File,
        expr: ExprId,
        lhs: ExprId,
        bounds: [Option<ExprId>; 3],
    ) -> Ty {
        let db = self.db;
        for expr in bounds.into_iter().flatten() {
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
        }
        let lhs_ty = self.infer_expr(file, lhs);
        match lhs_ty.kind() {
            TyKind::String(_) => self.string_ty(),
            TyKind::Bytes => self.bytes_ty(),
            TyKind::Tuple(Tuple::Simple(tys)) => Ty::union(tys.iter().cloned()),
            TyKind::Tuple(Tuple::Variable(ty)) => Ty::list(ty.clone()),
            TyKind::Range => Ty::list(self.int_ty()),
            TyKind::List(ty) | TyKind::Protocol(Protocol::Sequence(ty)) => Ty::list(ty.clone()),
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
}
