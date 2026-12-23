//! Literal values survive a new lowering without referring to either arena.

use std::mem::discriminant;

use crate::Name;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Literal;
use crate::def::Module;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyKind;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Constant {
    Scalar(Literal),
    List(Box<[Literal]>),
    Tuple(Box<[Literal]>),
}

impl Constant {
    fn collect(m: &Module, expr: &Expr) -> Option<Self> {
        let elements = |ids: &[ExprId]| {
            ids.iter()
                .map(|&id| literal(unparen(m, id)))
                .collect::<Option<Box<[_]>>>()
        };
        match expr {
            Expr::Tuple { exprs } => Some(Self::Tuple(elements(exprs)?)),
            Expr::List { exprs } => {
                // Empty and mixed lists infer list[Unknown], whose element
                // type can depend on mutations elsewhere in the module.
                let values = elements(exprs)?;
                let kind = discriminant(values.first()?);
                if values.iter().any(|v| discriminant(v) != kind) {
                    return None;
                }
                Some(Self::List(values))
            }
            _ => Some(Self::Scalar(literal(expr)?)),
        }
    }

    pub(super) fn scalar(&self) -> Option<&Literal> {
        match self {
            Self::Scalar(value) => Some(value),
            _ => None,
        }
    }

    pub(super) fn matches(&self, ty: &Ty) -> bool {
        match (self, ty.kind()) {
            (Self::Scalar(value), _) => matches_literal(value, ty),
            (Self::List(values), TyKind::List(item)) => {
                values.first().is_some_and(|v| matches_widened(v, item))
            }
            (Self::Tuple(values), TyKind::Tuple(Tuple::Simple(items))) => {
                values.len() == items.len()
                    && values
                        .iter()
                        .zip(items)
                        .all(|(v, t)| matches_literal(v, t) || matches_widened(v, t))
            }
            _ => false,
        }
    }
}

fn literal(expr: &Expr) -> Option<Literal> {
    let Expr::Literal { literal } = expr else {
        return None;
    };
    match literal {
        // The HIR omits the values of float and bytes literals.
        Literal::Float | Literal::Bytes => None,
        Literal::Int(n) if i64::try_from(*n).is_err() => None,
        _ => Some(literal.clone()),
    }
}

fn matches_literal(value: &Literal, ty: &Ty) -> bool {
    match (value, ty.kind()) {
        (Literal::Int(a), TyKind::Int(Some(b))) => i64::try_from(*a) == Ok(*b),
        (Literal::String(a), TyKind::String(Some(b))) => a == b,
        (Literal::Bool(a), TyKind::Bool(Some(b))) => a == b,
        (Literal::None, TyKind::None) => true,
        _ => false,
    }
}

fn matches_widened(value: &Literal, ty: &Ty) -> bool {
    matches!(
        (value, ty.kind()),
        (Literal::Int(_), TyKind::Int(None))
            | (Literal::String(_), TyKind::String(None))
            | (Literal::Bool(_), TyKind::Bool(None))
            | (Literal::None, TyKind::None)
    )
}

fn unparen(m: &Module, mut id: ExprId) -> &Expr {
    while let Expr::Paren { expr } = m[id] {
        id = expr;
    }
    &m[id]
}

pub(super) fn assignments(m: &Module, lhs: ExprId, rhs: ExprId) -> Option<Vec<(Name, Constant)>> {
    let mut result = Vec::new();
    let mut pending = vec![(lhs, rhs)];
    while let Some((lhs, rhs)) = pending.pop() {
        match (unparen(m, lhs), unparen(m, rhs)) {
            (Expr::Name { name }, value) if !name.is_missing() => {
                result.push((name.clone(), Constant::collect(m, value)?));
            }
            // Only fixed tuples give each target its own literal type.
            (Expr::Tuple { exprs: names } | Expr::List { exprs: names }, Expr::Tuple { exprs })
                if !names.is_empty() && names.len() == exprs.len() =>
            {
                pending.extend(names.iter().copied().zip(exprs.iter().copied()).rev());
            }
            _ => return None,
        }
    }
    Some(result)
}

/// Unsupported right-hand sides can still shadow other definitions.
pub(super) fn targets(m: &Module, lhs: ExprId) -> Option<Vec<Name>> {
    let mut names = Vec::new();
    let mut pending = vec![lhs];
    while let Some(id) = pending.pop() {
        match unparen(m, id) {
            Expr::Name { name } if !name.is_missing() => names.push(name.clone()),
            Expr::Tuple { exprs } | Expr::List { exprs } if !exprs.is_empty() => {
                pending.extend(exprs.iter().rev().copied());
            }
            _ => return None,
        }
    }
    Some(names)
}
