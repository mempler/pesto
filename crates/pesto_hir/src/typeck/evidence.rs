//! Keep a bounded sample of the constraints that inference actually considered.
//! Record interned types alongside the parameter cache. Only the explanation
//! request renders them, after leaving the type-checking context.
use smallvec::SmallVec;

use super::Struct;
use super::Ty;
use super::TyKind;
use super::with_tcx;
use crate::Db;
use crate::Param;
use crate::ParamInner;
use crate::Type;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConstraintSource {
    Annotation,
    Rule,
    Docstring,
    Default,
    Body,
    Caller,
}

#[derive(Clone, Default)]
pub(crate) struct ParamEvidence(SmallVec<[(ConstraintSource, Ty); 2]>);

impl ParamEvidence {
    pub(super) fn all_types(&self, safe: impl Fn(&Ty) -> bool) -> bool {
        self.0.iter().all(|(_, ty)| safe(ty))
    }

    pub(crate) fn record(&mut self, source: ConstraintSource, ty: &Ty) {
        if !self.0.iter().any(|(s, t)| *s == source && t == ty) {
            self.0.push((source, ty.clone()));
        }
    }

    pub(crate) fn sample(&mut self, source: ConstraintSource, candidates: &[Ty]) {
        for ty in candidates
            .iter()
            .filter(|ty| !ty.is_unknown() && !ty.is_any())
            .take(3)
        {
            self.record(source, ty);
        }
    }
}

impl Param {
    /// The unspecialized type and a sample of its constraints. A parameter
    /// inside a narrowed branch can have a different type at the cursor.
    pub fn inference_evidence(&self, db: &dyn Db) -> Option<(Type, Vec<(ConstraintSource, Type)>)> {
        let ParamInner::Param { func, index } = self.0 else {
            return None;
        };
        let file = func.file(db);
        let param = func.params(db)[index];
        Some(with_tcx(db, |tcx| {
            let inferred = tcx.infer_param(file, param);
            let constraints = tcx
                .cx
                .memo
                .file(file)
                .param_evidence
                .get(&param)
                .map_or_else(Vec::new, |ev| {
                    ev.0.iter()
                        .map(|(source, ty)| (*source, ty.clone().into()))
                        .collect()
                });
            (inferred.into(), constraints)
        }))
    }
}

impl Type {
    /// The rule view and its input type, before Bazel resolves labels to
    /// targets or projects executable and file attributes.
    pub fn attribute_input(&self, db: &dyn Db, name: &str) -> Option<(&str, Self)> {
        let TyKind::Struct(Some(view)) = self.ty.kind() else {
            return None;
        };
        let (kind, attrs) = match view {
            Struct::RuleAttributes { attrs, .. } => ("attr", attrs),
            Struct::TransitionAttributes(attrs) => ("transition", attrs),
            Struct::FieldSignature {
                projection: Some((kind, attrs)),
                ..
            } => (kind.as_str(), attrs),
            _ => return None,
        };
        let (_, attr) = attrs.attrs.iter().find(|(key, _)| key.as_str() == name)?;
        Some((kind, attr.as_ref()?.expected_ty(db).into()))
    }

    /// A strict subset of the union's alternatives, as selected by flow analysis.
    pub fn is_narrowed_union_of(&self, declared: &Self) -> bool {
        let TyKind::Union(arms) = declared.ty.kind() else {
            return false;
        };
        match self.ty.kind() {
            TyKind::Union(current) => {
                current.len() < arms.len() && current.iter().all(|ty| arms.contains(ty))
            }
            _ => arms.contains(&self.ty),
        }
    }
}
