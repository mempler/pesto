//! Bazel rule views and provider constructor results. Project only attributes
//! supported by the declaration and retain generic types for uncertain bindings.

use std::sync::Arc;

use pesto_common::File;

use super::Attribute;
use super::AttributeKind;
use super::Field;
use super::FieldInner;
use super::Provider;
use super::RuleAttributes;
use super::Struct;
use super::Ty;
use super::TyContext;
use super::TyKind;
use crate::Db;
use crate::Name;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::ExprId;
use crate::def::Module;
use crate::def::Stmt;
use crate::module;

impl RuleAttributes {
    pub(super) fn project(
        &self,
        db: &dyn Db,
        ty: impl Fn(&Attribute) -> Option<Ty>,
    ) -> Vec<(Field, Ty)> {
        self.attrs
            .iter()
            .filter_map(|(name, attr)| {
                let attr = attr.as_ref()?;
                let ty = ty(attr)?;
                Some((
                    Field(FieldInner::StructField {
                        name: name.clone(),
                        doc: attr.doc.map(|d| d.value(db).to_string()),
                    }),
                    ty,
                ))
            })
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct FileAccess {
    pub(super) executable: bool,
    pub(super) single_file: bool,
    pub(super) has_default: bool,
}

impl Attribute {
    pub(super) fn projected_file_type(&self, kind: &str, fallback: &Ty) -> Option<Ty> {
        match (kind, &self.kind) {
            ("executable", AttributeKind::Label) if self.files.executable => {}
            ("file", AttributeKind::Label) if self.files.single_file => {}
            ("files", AttributeKind::Label | AttributeKind::LabelList)
            | ("outputs", AttributeKind::Output) => return Some(fallback.clone()),
            ("outputs", AttributeKind::OutputList) => return Some(Ty::list(fallback.clone())),
            _ => return None,
        }
        Some(if self.mandatory || self.files.has_default {
            fallback.clone()
        } else {
            Ty::union([fallback.clone(), Ty::none()].into_iter())
        })
    }
}

impl Struct {
    pub(super) fn field_fallback(&self, field: &Name) -> Ty {
        let Self::FieldSignature { ty, projection } = self else {
            return Ty::unknown();
        };
        // An explicitly declared but ineligible attribute is not a File.
        // Leave the generic fallback for rules with partially known schemas.
        if let Some((_, attrs)) = projection
            && attrs.attrs.iter().any(|(name, _)| name == field)
        {
            return Ty::unknown();
        }
        ty.clone()
    }
}

impl Provider {
    // Constructor arguments refine fields without changing provider identity.
    // The declaration fixes field order. Missing values remain unknown.
    pub(super) fn merge_instances(&self, other: &Self) -> Option<Ty> {
        let (Self::Custom(left), Self::Custom(right)) = (self, other) else {
            return None;
        };
        if left.origin != right.origin {
            return None;
        }
        let mut joined = left.as_ref().clone();
        let fields = &mut joined.fields.as_mut()?.fields;
        for (field, rhs) in fields.iter_mut().zip(&right.fields.as_ref()?.fields) {
            field.ty = field
                .ty
                .take()
                .zip(rhs.ty.clone())
                .map(|(lhs, rhs)| Ty::union([lhs, rhs].into_iter()));
        }
        Some(TyKind::ProviderInstance(Self::Custom(Arc::new(joined))).intern())
    }

    pub(super) fn instantiate(&self, args: &[Argument], tys: &[Ty], raw: bool) -> Ty {
        let mut provider = self.clone();
        if let Self::Custom(data) = &mut provider
            && (!data.has_init || raw)
            && data.fields.is_some()
            && let Some(fields) = &mut Arc::make_mut(data).fields
        {
            for (arg, ty) in args.iter().zip(tys) {
                if let Argument::Keyword { name, .. } = arg
                    && let Some(field) = fields.fields.iter_mut().find(|field| field.name == *name)
                {
                    field.ty = Some(ty.widen());
                }
            }
        }
        TyKind::ProviderInstance(provider).intern()
    }
}

impl TyContext<'_> {
    pub(super) fn transition_attributes(&mut self, file: File, transition: ExprId) -> Ty {
        let attrs = transition_owner(module(self.db, file), transition).and_then(|owner| {
            let owner = self.infer_expr(file, owner);
            let TyKind::Rule(rule) = owner.kind() else {
                return None;
            };
            rule.attrs.clone().map(Struct::TransitionAttributes)
        });
        TyKind::Struct(attrs).intern()
    }
}

// Transitions run before label attributes are resolved to configured targets.
// Only project a schema for an unambiguous, direct use of cfg in the same file.
fn transition_owner(module: &Module, transition: ExprId) -> Option<ExprId> {
    let binding = module
        .top_level
        .iter()
        .find_map(|stmt| match module[*stmt] {
            Stmt::Assign { lhs, rhs, .. } if rhs == transition => Some(&module[lhs]),
            _ => None,
        });
    let uses_cfg = |args: &[Argument]| {
        keyword(args, "cfg").is_some_and(|cfg| {
            cfg == transition
                || (matches!(binding, Some(Expr::Name { .. })) && Some(&module[cfg]) == binding)
        })
    };
    let mut owners = module.top_level.iter().filter_map(|stmt| {
        let Stmt::Assign { rhs, .. } = module[*stmt] else {
            return None;
        };
        let Expr::Call { callee, args } = &module[rhs] else {
            return None;
        };
        if !matches!(&module[*callee], Expr::Name { name } if name.as_str() == "rule") {
            return None;
        }
        if uses_cfg(args) {
            return Some(rhs);
        }
        let Expr::Dict { entries } = &module[keyword(args, "attrs")?] else {
            return None;
        };
        entries
            .iter()
            .any(|e| matches!(&module[e.value], Expr::Call {args, ..} if uses_cfg(args)))
            .then_some(rhs)
    });
    let owner = owners.next()?;
    owners.next().is_none().then_some(owner)
}

fn keyword(args: &[Argument], key: &str) -> Option<ExprId> {
    args.iter().find_map(|arg| match arg {
        Argument::Keyword { name, expr } if name.as_str() == key => Some(*expr),
        _ => None,
    })
}
