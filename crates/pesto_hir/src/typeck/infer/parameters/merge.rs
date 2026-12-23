//! Combine concrete evidence and refine incomplete container types from callers.

use crate::typeck::Protocol;
use crate::typeck::Tuple;
use crate::typeck::Ty;
use crate::typeck::TyKind;

pub(in crate::typeck::infer) fn concrete_candidates(tys: impl IntoIterator<Item = Ty>) -> Vec<Ty> {
    tys.into_iter()
        .map(|ty| ty.widen())
        .filter(|ty| {
            !matches!(
                ty.kind(),
                TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never | TyKind::None
            )
        })
        .collect()
}

pub(in crate::typeck::infer) fn is_concrete_ty(ty: &Ty) -> bool {
    !ty.is_unknown() && !ty.is_any()
}

pub(in crate::typeck::infer) fn merge_inferred_param_ty(
    db: &dyn crate::Db,
    stardoc_ty: Option<Ty>,
    default_ty: Option<Ty>,
    has_none_default: bool,
    body_tys: Vec<Ty>,
) -> Ty {
    if let Some(ty) = stardoc_ty {
        let ty = ty.widen();
        if needs_outer_fallback(db, &ty) {
            let hints: Vec<Ty> = default_ty.into_iter().chain(body_tys).collect();
            if !hints.is_empty() {
                return refine_inner_with_outer(db, ty, hints, has_none_default);
            }
        }
        return attach_none_if_needed(ty, has_none_default);
    }

    let candidates = concrete_candidates(default_ty.into_iter().chain(body_tys));
    if candidates.is_empty() {
        return Ty::unknown();
    }

    let has_concrete_list = candidates
        .iter()
        .any(|t| matches!(t.kind(), TyKind::List(elem) if is_concrete_ty(elem)));
    let has_concrete_depset = candidates
        .iter()
        .any(|t| matches!(t.kind(), TyKind::Depset(elem) if is_concrete_ty(elem)));
    let has_concrete_dict = candidates.iter().any(|t| {
        matches!(
            t.kind(),
            TyKind::Dict(k, v, _) if is_concrete_ty(k) || is_concrete_ty(v)
        )
    });
    let has_concrete_iterable = candidates.iter().any(|t| {
        matches!(
            t.kind(),
            TyKind::List(_)
                | TyKind::Dict(_, _, _)
                | TyKind::Tuple(_)
                | TyKind::String(_)
                | TyKind::Bytes
                | TyKind::Range
        ) || matches!(
            t.kind(),
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if is_concrete_ty(elem)
        )
    });

    let mut refined = Vec::new();
    for ty in &candidates {
        match ty.kind() {
            TyKind::List(elem) if !is_concrete_ty(elem) && has_concrete_list => {}
            TyKind::Depset(elem) if !is_concrete_ty(elem) && has_concrete_depset => {}
            TyKind::Dict(k, v, _)
                if !is_concrete_ty(k) && !is_concrete_ty(v) && has_concrete_dict => {}
            TyKind::Dict(k, v, _)
                if !is_concrete_ty(v)
                    && candidates.iter().any(|other| {
                        matches!(
                            other.kind(),
                            TyKind::Dict(ok, ov, _) if ok == k && is_concrete_ty(ov)
                        )
                    }) => {}
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if !is_concrete_ty(elem) && has_concrete_iterable => {}
            TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem))
                if candidates
                    .iter()
                    .any(|other| matches!(other.kind(), TyKind::List(le) if le == elem)) => {}
            _ => refined.push(ty.clone()),
        }
    }

    if refined.is_empty() {
        return Ty::unknown();
    }

    let merged = Ty::union(refined.into_iter());
    attach_none_if_needed(merged, has_none_default)
}

pub(in crate::typeck::infer) fn ty_contains_unknown_or_any(ty: &Ty) -> bool {
    contains_unknown(ty, false)
}

pub(in crate::typeck::infer) fn ty_contains_unknown_any_or_union(ty: &Ty) -> bool {
    contains_unknown(ty, true)
}

fn contains_unknown(ty: &Ty, include_unions: bool) -> bool {
    let check = |ty: &Ty| contains_unknown(ty, include_unions);
    match ty.kind() {
        TyKind::Unknown | TyKind::Any | TyKind::Unbound => true,
        TyKind::List(t)
        | TyKind::Depset(t)
        | TyKind::Tuple(Tuple::Variable(t))
        | TyKind::Protocol(Protocol::Iterable(t) | Protocol::Sequence(t)) => check(t),
        TyKind::Dict(k, v, _) => check(k) || check(v),
        TyKind::Union(_) if include_unions => true,
        TyKind::Tuple(Tuple::Simple(ts)) | TyKind::Union(ts) => ts.iter().any(check),
        _ => false,
    }
}

pub(super) fn needs_outer_fallback(db: &dyn crate::Db, ty: &Ty) -> bool {
    if ty.is_unknown() {
        return true;
    }
    if let Some(inner) = ty.unwrap_optional() {
        return needs_outer_fallback(db, &inner);
    }
    match ty.kind() {
        TyKind::List(elem) | TyKind::Depset(elem) => elem.is_unknown(),
        TyKind::Dict(k, v, _) => k.is_unknown() || v.is_unknown(),
        TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem)) => elem.is_unknown(),
        TyKind::BuiltinType(bt, None) => {
            matches!(bt.name(db).as_str(), "ctx" | "repository_ctx")
        }
        _ => false,
    }
}

fn attach_none_if_needed(ty: Ty, nullable: bool) -> Ty {
    if !nullable {
        return ty;
    }
    let already_nullable = match ty.kind() {
        TyKind::None => true,
        TyKind::Union(tys) => tys.iter().any(|t| matches!(t.kind(), TyKind::None)),
        _ => false,
    };
    if already_nullable {
        ty
    } else {
        Ty::union([ty, Ty::none()].into_iter())
    }
}

pub(super) fn refine_inner_with_outer(
    db: &dyn crate::Db,
    inner_ty: Ty,
    outer_tys: Vec<Ty>,
    nullable: bool,
) -> Ty {
    if outer_tys.is_empty() {
        return inner_ty;
    }
    if let Some(inner) = inner_ty.unwrap_optional() {
        return attach_none_if_needed(refine_inner_with_outer(db, inner, outer_tys, false), true);
    }
    let outer_ty = merge_inferred_param_ty(db, None, None, false, outer_tys);
    if outer_ty.is_unknown() {
        return inner_ty;
    }
    if inner_ty.is_unknown() {
        return attach_none_if_needed(outer_ty, nullable);
    }
    match (inner_ty.kind(), outer_ty.kind()) {
        (TyKind::List(ie), TyKind::List(oe)) if ie.is_unknown() && is_concrete_ty(oe) => {
            attach_none_if_needed(Ty::list(oe.clone()), nullable)
        }
        (TyKind::List(ie), TyKind::Union(variants))
            if ie.is_unknown() && variants.iter().all(|v| matches!(v.kind(), TyKind::List(_))) =>
        {
            let elems: Vec<Ty> = variants
                .iter()
                .filter_map(|v| match v.kind() {
                    TyKind::List(oe) if is_concrete_ty(oe) => Some(oe.clone()),
                    _ => None,
                })
                .collect();
            if elems.is_empty() {
                inner_ty
            } else {
                attach_none_if_needed(Ty::list(Ty::union(elems.into_iter())), nullable)
            }
        }
        (TyKind::Depset(ie), TyKind::Depset(oe)) if ie.is_unknown() && is_concrete_ty(oe) => {
            attach_none_if_needed(Ty::depset(oe.clone()), nullable)
        }
        (TyKind::Depset(ie), TyKind::Union(variants))
            if ie.is_unknown()
                && variants
                    .iter()
                    .all(|v| matches!(v.kind(), TyKind::Depset(_))) =>
        {
            let elems: Vec<Ty> = variants
                .iter()
                .filter_map(|v| match v.kind() {
                    TyKind::Depset(oe) if is_concrete_ty(oe) => Some(oe.clone()),
                    _ => None,
                })
                .collect();
            if elems.is_empty() {
                inner_ty
            } else {
                attach_none_if_needed(Ty::depset(Ty::union(elems.into_iter())), nullable)
            }
        }
        (TyKind::Dict(ik, iv, _), TyKind::Dict(ok, ov, _))
            if (ik.is_unknown() || iv.is_unknown())
                && (is_concrete_ty(ok) || is_concrete_ty(ov)) =>
        {
            let k = if ik.is_unknown() { ok } else { ik };
            let v = if iv.is_unknown() { ov } else { iv };
            attach_none_if_needed(Ty::dict(k.clone(), v.clone(), None), nullable)
        }
        (TyKind::Dict(ik, iv, _), TyKind::Union(variants))
            if (ik.is_unknown() || iv.is_unknown())
                && variants
                    .iter()
                    .all(|v| matches!(v.kind(), TyKind::Dict(_, _, _))) =>
        {
            let mut ks = Vec::new();
            let mut vs = Vec::new();
            for v in variants {
                if let TyKind::Dict(ok, ov, _) = v.kind() {
                    if is_concrete_ty(ok) {
                        ks.push(ok.clone());
                    }
                    if is_concrete_ty(ov) {
                        vs.push(ov.clone());
                    }
                }
            }
            if ks.is_empty() && vs.is_empty() {
                inner_ty
            } else {
                let k = if ik.is_unknown() && !ks.is_empty() {
                    Ty::union(ks.into_iter())
                } else {
                    ik.clone()
                };
                let v = if iv.is_unknown() && !vs.is_empty() {
                    Ty::union(vs.into_iter())
                } else {
                    iv.clone()
                };
                attach_none_if_needed(Ty::dict(k, v, None), nullable)
            }
        }
        (
            TyKind::Protocol(Protocol::Iterable(ie) | Protocol::Sequence(ie)),
            TyKind::List(_)
            | TyKind::Dict(_, _, _)
            | TyKind::Tuple(_)
            | TyKind::String(_)
            | TyKind::Bytes
            | TyKind::Range
            | TyKind::Protocol(Protocol::Iterable(_) | Protocol::Sequence(_)),
        ) if ie.is_unknown() => attach_none_if_needed(outer_ty, nullable),
        (TyKind::BuiltinType(it, None), TyKind::BuiltinType(ot, Some(_))) if it == ot => outer_ty,
        _ => inner_ty,
    }
}
