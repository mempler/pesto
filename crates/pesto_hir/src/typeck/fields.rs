//! Field lookup on values, including projected Bazel rule contexts and providers.

use std::sync::Arc;

use rustc_hash::FxHashSet;

use super::Attribute;
use super::ModuleExtension;
use super::Provider;
use super::RuleAttributes;
use super::RuleKind;
use super::Struct;
use super::Substitution;
use super::Ty;
use super::TyData;
use super::TyKind;
use super::resolve_builtin_type_ref;
use crate::Db;
use crate::Name;
use crate::typeck::builtins::BuiltinFunction;
use crate::typeck::builtins::BuiltinType;
use crate::typeck::builtins::builtin_types;
use crate::typeck::intrinsics::IntrinsicClass;
use crate::typeck::intrinsics::intrinsic_field_types;

impl Ty {
    pub(crate) fn fields<'a>(
        &'a self,
        db: &'a dyn Db,
    ) -> Option<Box<dyn Iterator<Item = (Field, Self)> + 'a>> {
        let kind = self.kind();
        if let Some(class) = kind.builtin_class(db) {
            return Some(Box::new(self.intrinsic_class_fields(db, class)));
        }

        let fields: Box<dyn Iterator<Item = (Field, Self)> + 'a> = match kind {
            TyKind::BuiltinType(ty, data) => Box::new(
                ty.fields(db)
                    .iter()
                    .enumerate()
                    .map(move |(index, field)| {
                        let resolved = resolve_builtin_type_ref(db, &field.type_ref).0;
                        let resolved = project_context_field(&field.name, resolved, data.as_ref());
                        let field = Field(FieldInner::BuiltinField { parent: *ty, index });
                        (field, resolved)
                    })
                    .chain(ty.methods(db).iter().map(|func| {
                        (
                            Field(FieldInner::BuiltinMethod { func: *func }),
                            TyKind::BuiltinFunction(*func).intern(),
                        )
                    })),
            ),
            TyKind::Union(tys) => {
                let mut fields = Vec::new();
                for ty in tys {
                    if let Some(members) = ty.fields(db) {
                        fields.extend(members);
                    }
                }
                Box::new(fields.into_iter())
            }
            TyKind::Struct(strukt) => {
                let entries: Vec<(Field, Self)> = match strukt.as_ref() {
                    Some(Struct::Inline { fields, .. }) => fields
                        .iter()
                        .map(|(name, ty)| {
                            (
                                Field(FieldInner::StructField {
                                    name: name.clone(),
                                    doc: None,
                                }),
                                ty.clone(),
                            )
                        })
                        .collect(),
                    Some(Struct::TransitionAttributes(attrs)) => {
                        attrs.project(db, |attr| Some(attr.expected_ty(db)))
                    }
                    Some(Struct::FieldSignature {
                        ty,
                        projection: Some((kind, attrs)),
                    }) => attrs.project(db, |attr| attr.projected_file_type(kind.as_str(), ty)),
                    Some(Struct::RuleAttributes { rule_kind, attrs }) => {
                        attrs.rule_fields(db, rule_kind)
                    }
                    _ => Vec::new(),
                };
                Box::new(entries.into_iter())
            }
            TyKind::ProviderInstance(provider) => match provider {
                Provider::Builtin(builtin_provider) => {
                    Box::new(builtin_provider.fields(db).iter().enumerate().map(
                        |(index, field)| {
                            (
                                Field(FieldInner::ProviderField {
                                    provider: provider.clone(),
                                    index,
                                }),
                                resolve_builtin_type_ref(db, &field.type_ref).0,
                            )
                        },
                    ))
                }
                Provider::Custom(custom_provider) => Box::new(
                    custom_provider
                        .fields
                        .as_ref()?
                        .fields
                        .iter()
                        .enumerate()
                        .map(|(index, field)| {
                            (
                                Field(FieldInner::ProviderField {
                                    provider: provider.clone(),
                                    index,
                                }),
                                field.ty.clone().unwrap_or_else(Self::unknown),
                            )
                        }),
                ),
            },
            TyKind::ModuleExtensionProxy(module_extension) => Box::new(
                module_extension
                    .tag_classes
                    .iter()
                    .flat_map(|tag_classes| tag_classes.iter())
                    .enumerate()
                    .map(|(index, data)| {
                        (
                            Field(FieldInner::ModuleExtensionProxyField {
                                module_extension: Arc::clone(module_extension),
                                index,
                            }),
                            TyKind::Tag(Arc::clone(&data.tag_class)).intern(),
                        )
                    }),
            ),
            TyKind::Target => Box::new(target_fields(db).into_iter()),
            _ => return None,
        };

        Some(fields)
    }

    fn intrinsic_class_fields<'a>(
        &'a self,
        db: &'a dyn Db,
        class: IntrinsicClass,
    ) -> impl Iterator<Item = (Field, Self)> + 'a {
        let fields = (0..class.fields(db).len()).map(move |index| {
            Field(FieldInner::IntrinsicField {
                parent: class,
                index,
            })
        });

        // Build the substitution for lists, depsets, and dicts.
        let mut subst = Substitution::new();
        match self.kind() {
            TyKind::List(ty) | TyKind::Depset(ty) => {
                subst.args.push(ty.clone());
            }
            TyKind::Dict(key_ty, value_ty, _) => {
                subst.args.push(key_ty.clone());
                subst.args.push(value_ty.clone());
            }
            _ => {}
        }

        let types = intrinsic_field_types(db, class)
            .field_tys(db)
            .iter()
            .map(move |binders| binders.substitute(&subst));
        fields.zip(types)
    }
}

// A rule implementation carries its declaration on ctx or repository_ctx.
// Both know their attributes, but only build rules expose file projections.
fn project_context_field(name: &Name, declared: Ty, data: Option<&TyData>) -> Ty {
    let (TyKind::Struct(signature), Some(TyData::Attributes(kind, attrs))) =
        (declared.kind(), data)
    else {
        return declared;
    };
    let projected = match (name.as_str(), kind, signature) {
        ("attr", _, _) => Struct::RuleAttributes {
            rule_kind: kind.clone(),
            attrs: Arc::clone(attrs),
        },
        (_, RuleKind::Build, Some(Struct::FieldSignature { ty, .. })) => Struct::FieldSignature {
            ty: ty.clone(),
            projection: Some((name.clone(), Arc::clone(attrs))),
        },
        _ => return declared,
    };
    TyKind::Struct(Some(projected)).intern()
}

fn target_fields(db: &dyn Db) -> [(Field, Ty); 5] {
    let types = builtin_types(db).types(db);
    let builtin = |name: &str| types.get(name).cloned().unwrap_or_else(Ty::unknown);
    let runfiles = builtin("runfiles");
    let field = |name, doc, ty| {
        (
            Field(FieldInner::StaticField {
                name,
                doc: Some(doc),
            }),
            ty,
        )
    };
    [
        field("label", "The identifier of the target.", Ty::label(db)),
        field(
            "files",
            "The set of Files in the default outputs for this target. Equivalent to target[DefaultInfo].files.",
            Ty::depset(builtin("File")),
        ),
        field(
            "default_runfiles",
            "The default runfiles for this target. Equivalent to target[DefaultInfo].default_runfiles.",
            runfiles.clone(),
        ),
        field(
            "data_runfiles",
            "The data runfiles for this target. Equivalent to target[DefaultInfo].data_runfiles.",
            runfiles,
        ),
        field(
            "files_to_run",
            "The FilesToRunProvider for this target. Equivalent to target[DefaultInfo].files_to_run.",
            builtin("FilesToRunProvider"),
        ),
    ]
}

impl RuleAttributes {
    fn rule_fields(&self, db: &dyn Db, kind: &RuleKind) -> Vec<(Field, Ty)> {
        let field = |name: &Name, attr: &Attribute| {
            let member = Field(FieldInner::StructField {
                name: name.clone(),
                doc: attr.doc.map(|d| d.value(db).to_string()),
            });
            (member, attr.resolved_ty(db, kind))
        };
        // Explicit attributes precede and shadow common fields on ctx.attr.
        let mut fields = Vec::new();
        let mut seen = FxHashSet::default();
        for (name, attr) in self.declared() {
            seen.insert(name);
            fields.push(field(name, attr));
        }
        for (name, attr) in kind.common_attrs(db) {
            if !seen.contains(name) {
                fields.push(field(name, attr));
            }
        }
        fields
    }
}

pub struct Field(pub(crate) FieldInner);

impl Field {
    pub fn name(&self, db: &dyn Db) -> Name {
        match &self.0 {
            FieldInner::BuiltinField { parent, index } => parent.fields(db)[*index].name.clone(),
            FieldInner::BuiltinMethod { func } => func.name(db),
            FieldInner::IntrinsicField { parent, index } => parent.fields(db)[*index].name.clone(),
            FieldInner::StructField { name, .. } => name.clone(),
            FieldInner::ProviderField { provider, index } => match provider {
                Provider::Builtin(provider) => provider.fields(db)[*index].name.clone(),
                Provider::Custom(provider) => provider
                    .fields
                    .as_ref()
                    .expect("expected provider fields")
                    .fields[*index]
                    .name
                    .clone(),
            },
            FieldInner::ModuleExtensionProxyField {
                module_extension,
                index,
            } => module_extension
                .tag_classes
                .as_ref()
                .expect("expected module_extension tag classes")[*index]
                .name
                .clone(),
            FieldInner::StaticField { name, .. } => Name::from_str(name),
        }
    }

    pub fn doc(&self, db: &dyn Db) -> String {
        match &self.0 {
            FieldInner::BuiltinField { parent, index } => parent.fields(db)[*index].doc.clone(),
            FieldInner::BuiltinMethod { func } => func.doc(db).clone(),
            FieldInner::IntrinsicField { parent, index } => parent.fields(db)[*index].doc.clone(),
            FieldInner::StructField { doc, .. } => doc.clone().unwrap_or_default(),
            FieldInner::ProviderField { provider, index } => match provider {
                Provider::Builtin(provider) => provider.fields(db)[*index].doc.clone(),
                Provider::Custom(provider) => provider
                    .fields
                    .as_ref()
                    .expect("expected provider fields")
                    .fields[*index]
                    .doc
                    .as_ref()
                    .map_or_default(Box::to_string),
            },
            FieldInner::ModuleExtensionProxyField {
                module_extension,
                index,
            } => module_extension
                .tag_classes
                .as_ref()
                .expect("expected module_extension tag classes")[*index]
                .tag_class
                .doc
                .as_ref()
                .map_or_default(|doc| doc.value(db).to_string()),
            FieldInner::StaticField { doc, .. } => doc.unwrap_or_default().to_string(),
        }
    }
}

pub(crate) enum FieldInner {
    BuiltinField {
        parent: BuiltinType,
        index: usize,
    },
    BuiltinMethod {
        func: BuiltinFunction,
    },
    IntrinsicField {
        parent: IntrinsicClass,
        index: usize,
    },
    StructField {
        name: Name,
        doc: Option<String>,
    },
    ProviderField {
        provider: Provider,
        index: usize,
    },
    ModuleExtensionProxyField {
        module_extension: Arc<ModuleExtension>,
        index: usize,
    },
    StaticField {
        name: &'static str,
        doc: Option<&'static str>,
    },
}
