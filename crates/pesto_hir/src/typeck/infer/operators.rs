//! Unary and binary operators, including union operands and short-circuit narrowing.

use std::sync::Arc;

use pesto_common::File;
use pesto_syntax::ast::ArithOp;
use pesto_syntax::ast::BinaryOp;
use pesto_syntax::ast::BitwiseOp;
use pesto_syntax::ast::LogicOp;
use pesto_syntax::ast::UnaryOp;
use smallvec::SmallVec;
use smallvec::smallvec;

use super::containers::merge_dict_literals;
use crate::def::ExprId;
use crate::def::InternedString;
use crate::display::DisplayWithDb;
use crate::typeck::Protocol;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyContext;
use crate::typeck::TyKind;

impl TyContext<'_> {
    pub(super) fn infer_unary_expr(
        &mut self,
        file: File,
        parent: ExprId,
        expr: ExprId,
        op: UnaryOp,
    ) -> Ty {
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

    pub(super) fn check_binary_op_pair(&self, op: &BinaryOp, lhs: &Ty, rhs: &Ty) -> Option<Ty> {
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
                    Some(TyKind::Int(x1.checked_add(*x2)).intern())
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

    pub(super) fn infer_binary_expr(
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
        let preview = self.shared_state.options.preview_diagnostics;
        let (lhs_effective, rhs_effective) = if preview || matches!(op, BinaryOp::Logic(_)) {
            (lhs.clone(), rhs.clone())
        } else {
            (
                lhs.unwrap_optional().unwrap_or_else(|| lhs.clone()),
                rhs.unwrap_optional().unwrap_or_else(|| rhs.clone()),
            )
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
                // Pairs involving dynamic values are already accepted by
                // check_binary_op_pair. An invalid pair is concrete evidence.
                if has_dynamic && !preview {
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
                    TyKind::Int(x1.checked_add(*x2)).intern()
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
}
