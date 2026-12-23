use std::cell::Cell;
use std::fmt::Write;
use std::iter;
use std::panic;
use std::panic::UnwindSafe;
use std::sync::Arc;

use crossbeam::atomic::AtomicCell;
use either::Either;
use parking_lot::Mutex;
use pesto_common::Diagnostic;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_intern::Interned;
use pesto_intern::impl_internable;
use pesto_syntax::ast::SyntaxNodePtr;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use smallvec::smallvec;

use crate::Db;
use crate::Name;
use crate::Param;
use crate::ParamInner;
use crate::def::ExprId;
use crate::def::InternedString;
use crate::def::LoadItemId;
use crate::def::LoadStmt;
use crate::def::Param as HirDefParam;
use crate::def::ParamId;
use crate::def::StmtId;
use crate::def::codeflow::FlowNodeId;
use crate::def::scope::ExecutionScopeId;
use crate::def::scope::FunctionDef;
use crate::module;
use crate::source_map;
use crate::typeck::builtins::BuiltinFunction;
use crate::typeck::builtins::BuiltinFunctionParam;
use crate::typeck::builtins::BuiltinProvider;
use crate::typeck::builtins::BuiltinType;
use crate::typeck::builtins::builtin_types;
use crate::typeck::builtins::common_attributes_query;
use crate::typeck::intrinsics::IntrinsicClass;
use crate::typeck::intrinsics::IntrinsicFunction;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::intrinsics::Intrinsics;
use crate::typeck::intrinsics::intrinsic_field_types;
use crate::typeck::intrinsics::intrinsic_types;

mod call;
pub(crate) mod evidence;
mod infer;
mod metrics;
mod rules;
mod termination;

#[cfg(test)]
mod tests;

pub(crate) mod builtins;
pub(crate) mod intrinsics;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileExprId {
    pub file: File,
    pub expr: ExprId,
}

impl FileExprId {
    fn new(file: File, expr: ExprId) -> Self {
        Self { file, expr }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileParamId {
    pub(crate) file: File,
    pub(crate) param: ParamId,
}

impl FileParamId {
    fn new(file: File, param: ParamId) -> Self {
        Self { file, param }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileLoadStmt {
    pub(crate) file: File,
    pub(crate) load_stmt: LoadStmt,
}

impl FileLoadStmt {
    fn new(file: File, load_stmt: LoadStmt) -> Self {
        Self { file, load_stmt }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileLoadItemId {
    pub(crate) file: File,
    pub(crate) load_item: LoadItemId,
}

impl FileLoadItemId {
    fn new(file: File, load_item: LoadItemId) -> Self {
        Self { file, load_item }
    }
}

#[derive(Debug)]

pub enum Cancelled {
    Salsa(salsa::Cancelled),
    Typecheck(TypecheckCancelled),
}

impl Cancelled {
    pub fn catch<F, T>(f: F) -> Result<T, Self>
    where
        F: FnOnce() -> T + UnwindSafe,
    {
        match panic::catch_unwind(f) {
            Ok(t) => Ok(t),
            Err(payload) => match payload.downcast::<salsa::Cancelled>() {
                Ok(cancelled) => Err(Self::Salsa(*cancelled)),
                Err(payload) => match payload.downcast::<TypecheckCancelled>() {
                    Ok(cancelled) => Err(Self::Typecheck(*cancelled)),
                    Err(payload) => panic::resume_unwind(payload),
                },
            },
        }
    }
}

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Salsa(err) => err.fmt(f),
            Self::Typecheck(err) => err.fmt(f),
        }
    }
}

#[derive(Debug)]

pub struct TypecheckCancelled;

impl TypecheckCancelled {
    pub(crate) fn throw(self) -> ! {
        panic::resume_unwind(Box::new(self))
    }
}

impl std::fmt::Display for TypecheckCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("type inference cancelled")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Clone, Debug)]
pub struct InferenceOptions {
    pub infer_ctx_attributes: bool,
    pub use_code_flow_analysis: bool,
    pub allow_unused_definitions: bool,
    pub preview_diagnostics: bool,
}

impl Default for InferenceOptions {
    fn default() -> Self {
        Self {
            infer_ctx_attributes: true,
            use_code_flow_analysis: true,
            allow_unused_definitions: false,
            preview_diagnostics: false,
        }
    }
}

#[derive(Default)]
struct SharedState {
    cancelled: AtomicCell<bool>,
    options: InferenceOptions,
}

/// A reference to a type in a source file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TypeRef {
    /// A named type, e.g. `string` or `dict[int, bool]`
    Name(Name, Option<Box<[Self]>>),
    /// A potentially-qualified type as specified by a type comment.
    Path(SmallVec<[Name; 1]>, Option<Box<[Self]>>),
    /// A union of one or more types, e.g. `int | None`
    Union(Vec<Self>),
    /// A provider type created with `provider()`, Bazel-only
    Provider(BuiltinProvider),
    /// Used to indicate a variable-length tuple, e.g. `tuple[int, ...]`
    Ellipsis,
    /// An unknown type
    Unknown,
}

impl TypeRef {
    pub(crate) fn from_str_opt(name: &str) -> Self {
        if name.is_empty() {
            Self::Unknown
        } else {
            Self::Name(Name::from_str(name), None)
        }
    }

    pub(crate) fn is_unknown(&self) -> bool {
        self == &Self::Unknown
    }
}

impl std::fmt::Display for TypeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn write_type_args_opt(
            f: &mut std::fmt::Formatter<'_>,
            args: Option<&[TypeRef]>,
        ) -> std::fmt::Result {
            if let Some(args) = args {
                f.write_char('[')?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    arg.fmt(f)?;
                }
                f.write_char(']')
            } else {
                Ok(())
            }
        }

        match self {
            Self::Name(name, args) => {
                f.write_str(name.as_str())?;
                write_type_args_opt(f, args.as_deref())
            }
            Self::Path(segments, args) if !segments.is_empty() => {
                f.write_str(segments.last().unwrap().as_str())?;
                write_type_args_opt(f, args.as_deref())
            }
            Self::Union(names) => {
                for (i, type_ref) in names.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" | ")?;
                    }
                    type_ref.fmt(f)?;
                }
                Ok(())
            }
            Self::Ellipsis => f.write_str("..."),
            _ => f.write_str("Unknown"),
        }
    }
}

/// A reference to a function type, i.e. in a function type comment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FunctionTypeRef(pub Vec<TypeRef>, pub TypeRef);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ty(Interned<TyKind>);

impl Ty {
    pub(crate) fn kind(&self) -> &TyKind {
        &self.0
    }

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
                        let resolved = match (resolved.kind(), data) {
                            // If `TyData` is set, this means the current type is either `ctx` or `repository_ctx`.
                            // Override the `attr` field for both of these types.
                            (TyKind::Struct(_), Some(TyData::Attributes(kind, attrs)))
                                if field.name.as_str() == "attr" =>
                            {
                                TyKind::Struct(Some(Struct::RuleAttributes {
                                    rule_kind: kind.clone(),
                                    attrs: Arc::clone(attrs),
                                }))
                                .intern()
                            }
                            (
                                TyKind::Struct(Some(Struct::FieldSignature { ty, .. })),
                                Some(TyData::Attributes(RuleKind::Build, attrs)),
                            ) => TyKind::Struct(Some(Struct::FieldSignature {
                                ty: ty.clone(),
                                projection: Some((field.name.clone(), Arc::clone(attrs))),
                            }))
                            .intern(),
                            _ => resolved,
                        };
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
                // TODO(withered-magic): Can probably do better than a Vec here?
                let mut acc = Vec::new();
                for ty in tys {
                    let Some(fields) = ty.fields(db) else {
                        continue;
                    };

                    for (field, ty) in fields {
                        acc.push((field, ty));
                    }
                }
                Box::new(acc.into_iter())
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
                        let mut out = Vec::new();
                        let mut seen = FxHashSet::default();
                        for (name, attr) in &attrs.attrs {
                            if let Some(attr) = attr {
                                seen.insert(name.clone());
                                out.push((
                                    Field(FieldInner::StructField {
                                        name: name.clone(),
                                        doc: attr.doc.map(|d| d.value(db).to_string()),
                                    }),
                                    attr.resolved_ty(db, rule_kind),
                                ));
                            }
                        }
                        let common = common_attributes_query(db);
                        let common_attrs = match rule_kind {
                            RuleKind::Build => common.build(db),
                            RuleKind::Repository => common.repository(db),
                        };
                        for (name, attr) in common_attrs {
                            if !seen.contains(name) {
                                out.push((
                                    Field(FieldInner::StructField {
                                        name: name.clone(),
                                        doc: attr.doc.map(|d| d.value(db).to_string()),
                                    }),
                                    attr.resolved_ty(db, rule_kind),
                                ));
                            }
                        }
                        out
                    }
                    _ => Vec::new(),
                };
                Box::new(entries.into_iter())
            }
            TyKind::ProviderInstance(provider) => {
                match provider {
                    Provider::Builtin(builtin_provier) => {
                        Box::new(builtin_provier.fields(db).iter().enumerate().map(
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
                }
            }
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
            TyKind::Target => {
                let btypes = builtin_types(db).types(db);
                let label_ty = Self::label(db);
                let file_ty = btypes.get("File").cloned().unwrap_or_else(Self::unknown);
                let depset_ty = Self::depset(file_ty);
                let runfiles_ty = btypes
                    .get("runfiles")
                    .cloned()
                    .unwrap_or_else(Self::unknown);
                let files_to_run_ty = btypes
                    .get("FilesToRunProvider")
                    .cloned()
                    .unwrap_or_else(Self::unknown);
                Box::new(
                        [
                            (
                                Field(FieldInner::StaticField {
                                    name: "label",
                                    doc: Some("The identifier of the target."),
                                }),
                                label_ty,
                            ),
                            (
                                Field(FieldInner::StaticField {
                                    name: "files",
                                    doc: Some("The set of Files in the default outputs for this target. Equivalent to target[DefaultInfo].files."),
                                }),
                                depset_ty,
                            ),
                            (
                                Field(FieldInner::StaticField {
                                    name: "default_runfiles",
                                    doc: Some("The default runfiles for this target. Equivalent to target[DefaultInfo].default_runfiles."),
                                }),
                                runfiles_ty.clone(),
                            ),
                            (
                                Field(FieldInner::StaticField {
                                    name: "data_runfiles",
                                    doc: Some("The data runfiles for this target. Equivalent to target[DefaultInfo].data_runfiles."),
                                }),
                                runfiles_ty,
                            ),
                            (
                                Field(FieldInner::StaticField {
                                    name: "files_to_run",
                                    doc: Some("The FilesToRunProvider for this target. Equivalent to target[DefaultInfo].files_to_run."),
                                }),
                                files_to_run_ty,
                            ),
                        ]
                        .into_iter(),
                    )
            }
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

    pub(crate) fn params<'a>(
        &'a self,
        db: &'a dyn Db,
    ) -> Option<impl Iterator<Item = (Param, Self)> + 'a> {
        Some(match self.kind() {
            TyKind::Function(def) => Params::Simple(def.func().params(db).iter().enumerate().map(
                |(index, param)| {
                    let file = def.func().file(db);
                    let ty = with_tcx(db, |tcx| tcx.infer_param(file, *param));
                    let param = Param(ParamInner::Param {
                        func: def.func(),
                        index,
                    });
                    (param, ty)
                },
            )),
            TyKind::IntrinsicFunction(func, subst) => {
                Params::Intrinsic(func.params(db).iter().enumerate().map(|(index, param)| {
                    let ty = param
                        .ty()
                        .unwrap_or_else(Self::unknown)
                        .substitute(&subst.args);
                    let param = Param(ParamInner::IntrinsicParam {
                        parent: *func,
                        index,
                    });
                    (param, ty)
                }))
            }
            TyKind::BuiltinFunction(func) => {
                Params::Builtin(func.params(db).iter().enumerate().map(|(index, param)| {
                    let ty = resolve_builtin_type_ref_opt(db, param.type_ref());
                    let ty = match param {
                        BuiltinFunctionParam::Simple { .. } => ty,
                        BuiltinFunctionParam::ArgsList { .. } => {
                            TyKind::Tuple(Tuple::Variable(ty)).intern()
                        }
                        BuiltinFunctionParam::KwargsDict { .. } => {
                            Self::dict(Self::string(), ty, None)
                        }
                    };
                    let param = Param(ParamInner::BuiltinParam {
                        parent: *func,
                        index,
                    });
                    (param, ty)
                }))
            }
            TyKind::Rule(Rule { attrs, kind, .. }) => {
                let common = common_attributes_query(db);
                let mut common_attrs = match kind {
                    RuleKind::Build => common.build(db),
                    RuleKind::Repository => common.repository(db),
                }
                .iter()
                .enumerate()
                .map(|(index, (_, attr))| {
                    (
                        Param(RuleParam::BuiltinKeyword(kind.clone(), index).into()),
                        attr.expected_ty(db),
                    )
                });

                // This chaining is done to put the `name` attribute first.
                Params::Rule(
                    common_attrs
                        .next()
                        .into_iter()
                        .chain(
                            attrs
                                .as_ref()
                                .map(|attrs| {
                                    attrs.attrs.iter().filter_map(|(name, attr)| {
                                        attr.as_ref().map(|attr| {
                                            (
                                                Param(
                                                    RuleParam::Keyword {
                                                        name: name.clone(),
                                                        attr: attr.clone(),
                                                    }
                                                    .into(),
                                                ),
                                                attr.expected_ty(db),
                                            )
                                        })
                                    })
                                })
                                .into_iter()
                                .flatten(),
                        )
                        .chain(common_attrs)
                        .chain(iter::once((
                            Param(RuleParam::Kwargs.into()),
                            TyKind::Dict(Self::string(), Self::any(), None).intern(),
                        ))),
                )
            }
            TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                Params::Provider(match provider {
                    Provider::Builtin(builtin_provider) => {
                        ProviderParams::Builtin(builtin_provider.params(db).iter().enumerate().map(
                            |(index, param)| {
                                (
                                    Param(ParamInner::ProviderParam {
                                        provider: provider.clone(),
                                        index,
                                    }),
                                    resolve_builtin_type_ref_opt(db, param.type_ref()),
                                )
                            },
                        ))
                    }
                    Provider::Custom(custom_provider) => {
                        ProviderParams::Custom(custom_provider.fields.iter().flat_map(|fields| {
                            fields.fields.iter().enumerate().map(|(index, _)| {
                                (
                                    Param(ParamInner::ProviderParam {
                                        provider: provider.clone(),
                                        index,
                                    }),
                                    Self::unknown(),
                                )
                            })
                        }))
                    }
                })
            }
            TyKind::Tag(tag_class) => Params::Tag(
                tag_class
                    .attrs
                    .iter()
                    .flat_map(|attrs| attrs.iter())
                    .map(|data| {
                        (
                            Param(
                                TagParam::Keyword {
                                    name: data.name.clone(),
                                    attr: data.attr.clone(),
                                }
                                .into(),
                            ),
                            data.attr.expected_ty(db),
                        )
                    })
                    .chain(iter::once((
                        Param(TagParam::Kwargs.into()),
                        TyKind::Dict(Self::string(), Self::any(), None).intern(),
                    ))),
            ),
            TyKind::Macro(makro) => Params::Macro(
                makro
                    .attrs
                    .as_ref()
                    .map(|attrs| {
                        attrs.attrs.iter().filter_map(|(name, attr)| {
                            attr.as_ref().map(|attr| {
                                (
                                    Param(
                                        RuleParam::Keyword {
                                            name: name.clone(),
                                            attr: attr.clone(),
                                        }
                                        .into(),
                                    ),
                                    attr.expected_ty(db),
                                )
                            })
                        })
                    })
                    .into_iter()
                    .flatten(),
            ),
            TyKind::Subrule(subrule) => {
                let impl_fn = subrule.implementation.as_ref()?;
                let func = impl_fn.func();
                let file = func.file(db);
                let mod_info = module(db, file);
                Params::Subrule(func.params(db).iter().enumerate().skip(1).filter_map(
                    move |(index, param)| {
                        if subrule.has_attr(mod_info[*param].name()) {
                            return None;
                        }
                        let ty = with_tcx(db, |tcx| tcx.infer_param(file, *param));
                        let param = Param(ParamInner::Param { func, index });
                        Some((param, ty))
                    },
                ))
            }
            _ => return None,
        })
    }

    pub(crate) fn ret_ty(&self, db: &dyn Db) -> Option<Self> {
        Some(match self.kind() {
            TyKind::Function(def) => with_tcx(db, |tcx| tcx.infer_func_ret_ty(def)),
            TyKind::IntrinsicFunction(func, subst) => func.ret_ty(db).substitute(&subst.args),
            TyKind::BuiltinFunction(func) => resolve_builtin_type_ref(db, func.ret_type_ref(db)).0,
            TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                TyKind::ProviderInstance(provider.clone()).intern()
            }
            TyKind::Subrule(subrule) => {
                let impl_fn = subrule.implementation.as_ref()?;
                with_tcx(db, |tcx| tcx.infer_func_ret_ty(impl_fn))
            }
            TyKind::Tag(_) | TyKind::Macro(_) | TyKind::Rule(_) => Self::none(),
            _ => return None,
        })
    }

    pub(crate) fn none() -> Self {
        TyKind::None.intern()
    }

    pub(crate) fn unknown() -> Self {
        TyKind::Unknown.intern()
    }

    pub(crate) fn any() -> Self {
        TyKind::Any.intern()
    }

    pub(crate) fn never() -> Self {
        TyKind::Never.intern()
    }

    pub(crate) fn bool() -> Self {
        TyKind::Bool(None).intern()
    }

    pub(crate) fn int() -> Self {
        TyKind::Int(None).intern()
    }

    pub(crate) fn string() -> Self {
        TyKind::String(None).intern()
    }

    pub(crate) fn list(ty: Self) -> Self {
        TyKind::List(ty).intern()
    }

    pub(crate) fn depset(ty: Self) -> Self {
        TyKind::Depset(ty).intern()
    }

    pub(crate) fn dict(key_ty: Self, value_ty: Self, known_keys: Option<Arc<DictLiteral>>) -> Self {
        TyKind::Dict(key_ty, value_ty, known_keys).intern()
    }

    pub(crate) fn union(tys: impl Iterator<Item = Self>) -> Self {
        let mut unique_tys: SmallVec<[Self; 2]> = smallvec![];

        // Deduplicate types. Dicts and structs are handled separately because the metadata
        // that they store // (for their declarations, etc.) is not relevant to determining
        // whether or not types are duplicates.
        for ty in tys {
            let mut check_unique = |ty: Self| {
                let ty = ty.normalize();
                if unique_tys
                    .iter()
                    .any(|unique_ty: &Self| Self::eq(&ty, &unique_ty.clone().normalize()))
                {
                    return;
                }
                for existing in &mut unique_tys {
                    if let Some(merged) = Self::merge_compatible_container(existing, &ty) {
                        *existing = merged;
                        return;
                    }
                }
                unique_tys.push(ty);
            };
            match ty.kind() {
                TyKind::Union(tys) => {
                    tys.iter().cloned().for_each(check_unique);
                }
                TyKind::Never => {}
                _ => check_unique(ty),
            }
        }

        match unique_tys.len() {
            0 => Self::never(),
            1 => unique_tys.into_iter().next().unwrap(),
            _ => TyKind::Union(unique_tys).intern(),
        }
    }

    pub(crate) fn target() -> Self {
        TyKind::Target.intern()
    }

    pub(crate) fn label(db: &dyn Db) -> Self {
        builtin_types(db)
            .types(db)
            .get("Label")
            .cloned()
            .unwrap_or_else(|| TyKind::BuiltinType(fallback_label_type(db), None).intern())
    }

    fn is_any(&self) -> bool {
        self.kind() == &TyKind::Any
    }

    pub(crate) fn is_unknown(&self) -> bool {
        self.kind() == &TyKind::Unknown || self.kind() == &TyKind::Unbound
    }

    pub(crate) fn widen(&self) -> Self {
        match self.kind() {
            TyKind::Bool(Some(_)) => Self::bool(),
            TyKind::Int(Some(_)) => Self::int(),
            TyKind::String(Some(_)) => Self::string(),
            TyKind::List(ty) => Self::list(ty.widen()),
            TyKind::Depset(ty) => Self::depset(ty.widen()),
            TyKind::Dict(k, v, lit) => {
                let widened_lit = lit.as_ref().map(|lit| {
                    Arc::new(DictLiteral {
                        expr: lit.expr,
                        known_keys: lit
                            .known_keys
                            .iter()
                            .map(|(k, v)| (*k, v.widen()))
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    })
                });
                Self::dict(k.widen(), v.widen(), widened_lit)
            }
            TyKind::Tuple(Tuple::Simple(tys)) => {
                TyKind::Tuple(Tuple::Simple(tys.iter().map(Self::widen).collect())).intern()
            }
            TyKind::Tuple(Tuple::Variable(ty)) => {
                TyKind::Tuple(Tuple::Variable(ty.widen())).intern()
            }
            TyKind::Union(tys) => Self::union(tys.iter().map(Self::widen)),
            TyKind::Protocol(Protocol::Iterable(ty)) => {
                TyKind::Protocol(Protocol::Iterable(ty.widen())).intern()
            }
            TyKind::Protocol(Protocol::Sequence(ty)) => {
                TyKind::Protocol(Protocol::Sequence(ty.widen())).intern()
            }
            _ => self.clone(),
        }
    }

    pub(crate) fn unwrap_optional(&self) -> Option<Self> {
        match self.kind() {
            TyKind::Union(tys) if tys.iter().any(|t| matches!(t.kind(), TyKind::None)) => {
                let non_none: SmallVec<[Self; 2]> = tys
                    .iter()
                    .filter(|t| !matches!(t.kind(), TyKind::None))
                    .cloned()
                    .collect();
                if non_none.is_empty() {
                    None
                } else {
                    Some(Self::union(non_none.into_iter()))
                }
            }
            _ => None,
        }
    }

    pub(crate) fn is_unbound(&self) -> bool {
        self.kind() == &TyKind::Unbound
    }

    pub(crate) fn is_possibly_unbound(&self) -> bool {
        match self.kind() {
            TyKind::Union(tys) => tys.iter().any(Self::is_possibly_unbound),
            TyKind::Unbound => true,
            _ => false,
        }
    }

    pub(crate) fn substitute(&self, args: &[Self]) -> Self {
        match self.kind() {
            TyKind::List(ty) => Self::list(ty.substitute(args)),
            TyKind::Depset(ty) => Self::depset(ty.substitute(args)),
            TyKind::Tuple(tup) => match tup {
                Tuple::Simple(tys) => TyKind::Tuple(Tuple::Simple(
                    tys.iter().map(|ty| ty.substitute(args)).collect(),
                )),
                Tuple::Variable(ty) => TyKind::Tuple(Tuple::Variable(ty.substitute(args))),
            }
            .intern(),
            TyKind::Dict(key_ty, value_ty, lit) => Self::dict(
                key_ty.substitute(args),
                value_ty.substitute(args),
                lit.clone(),
            ),
            TyKind::IntrinsicFunction(data, subst) => {
                TyKind::IntrinsicFunction(*data, subst.substitute(args)).intern()
            }
            TyKind::BoundVar(index) => args[*index].clone(),
            _ => self.clone(),
        }
    }

    pub(crate) fn known_keys(&self) -> Option<&[(InternedString, Self)]> {
        match self.kind() {
            TyKind::Dict(_, _, known_keys) => known_keys.as_ref().map(|lit| &*lit.known_keys),
            _ => None,
        }
    }

    fn eq(ty1: &Self, ty2: &Self) -> bool {
        match (ty1.kind(), ty2.kind()) {
            (TyKind::List(ty1), TyKind::List(ty2)) => Self::eq(ty1, ty2),
            (TyKind::Depset(ty1), TyKind::Depset(ty2)) => Self::eq(ty1, ty2),
            (TyKind::Dict(key_ty1, value_ty1, _), TyKind::Dict(key_ty2, value_ty2, _)) => {
                Self::eq(key_ty1, key_ty2) && Self::eq(value_ty1, value_ty2)
            }
            (TyKind::Tuple(Tuple::Simple(tys1)), TyKind::Tuple(Tuple::Simple(tys2))) => {
                tys1.len() == tys2.len()
                    && tys1
                        .iter()
                        .zip(tys2.iter())
                        .all(|(ty1, ty2)| Self::eq(ty1, ty2))
            }
            (TyKind::Tuple(Tuple::Variable(ty1)), TyKind::Tuple(Tuple::Variable(ty2))) => {
                Self::eq(ty1, ty2)
            }
            (
                TyKind::Protocol(Protocol::Iterable(ty1)),
                TyKind::Protocol(Protocol::Iterable(ty2)),
            )
            | (
                TyKind::Protocol(Protocol::Sequence(ty1)),
                TyKind::Protocol(Protocol::Sequence(ty2)),
            ) => Self::eq(ty1, ty2),
            (TyKind::Struct(_), TyKind::Struct(_)) => true,
            (TyKind::Union(tys1), TyKind::Union(tys2)) => {
                // Check that the union types have the same cardinality.
                if tys1.len() != tys2.len() {
                    return false;
                }

                // Check that for each type in the first union, there is an equal type in the second union.
                // This only works assuming the `TyKind::Union` was created with `Ty::union()`.
                tys1.iter()
                    .all(|ty1| tys2.iter().any(|ty2| Self::eq(ty1, ty2)))
            }
            (TyKind::Attribute(_), TyKind::Attribute(_)) => true,
            (TyKind::BuiltinType(ty1, _), TyKind::BuiltinType(ty2, _)) => ty1 == ty2,
            _ => ty1 == ty2,
        }
    }

    pub(crate) fn merge_compatible_container(ty1: &Self, ty2: &Self) -> Option<Self> {
        if Self::eq(ty1, ty2) {
            if let (TyKind::Dict(k1, v1, lit1), TyKind::Dict(_, _, lit2)) = (ty1.kind(), ty2.kind())
                && lit1 != lit2
            {
                return Some(Self::dict(k1.clone(), v1.clone(), None));
            }
            return Some(ty1.clone());
        }

        match (ty1.kind(), ty2.kind()) {
            (TyKind::ProviderInstance(left), TyKind::ProviderInstance(right)) => {
                left.merge_instances(right)
            }
            (TyKind::List(e1), TyKind::List(e2)) => {
                if e1.is_unknown() {
                    Some(Self::list(e2.clone()))
                } else if e2.is_unknown() {
                    Some(Self::list(e1.clone()))
                } else {
                    Self::merge_compatible_container(e1, e2).map(Self::list)
                }
            }
            (TyKind::Depset(e1), TyKind::Depset(e2)) => {
                if e1.is_unknown() {
                    Some(Self::depset(e2.clone()))
                } else if e2.is_unknown() {
                    Some(Self::depset(e1.clone()))
                } else {
                    Self::merge_compatible_container(e1, e2).map(Self::depset)
                }
            }
            (TyKind::Tuple(Tuple::Variable(e1)), TyKind::Tuple(Tuple::Variable(e2))) => {
                if e1.is_unknown() {
                    Some(TyKind::Tuple(Tuple::Variable(e2.clone())).intern())
                } else if e2.is_unknown() {
                    Some(TyKind::Tuple(Tuple::Variable(e1.clone())).intern())
                } else {
                    Self::merge_compatible_container(e1, e2)
                        .map(|e| TyKind::Tuple(Tuple::Variable(e)).intern())
                }
            }
            (TyKind::Dict(k1, v1, _), TyKind::Dict(k2, v2, _)) => {
                if k1.is_unknown() && v1.is_unknown() {
                    Some(Self::dict(k2.clone(), v2.clone(), None))
                } else if k2.is_unknown() && v2.is_unknown() {
                    Some(Self::dict(k1.clone(), v1.clone(), None))
                } else {
                    let k = Self::merge_compatible_container(k1, k2)?;
                    let v = Self::merge_compatible_container(v1, v2)?;
                    Some(Self::dict(k, v, None))
                }
            }
            _ => None,
        }
    }

    fn normalize(self) -> Self {
        match self.kind() {
            TyKind::Bool(_) => Self::bool(),
            TyKind::Int(_) => Self::int(),
            TyKind::String(_) => Self::string(),
            TyKind::Attribute(_) => TyKind::Attribute(None).intern(),
            _ => self,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RuleParam {
    Keyword { name: Name, attr: Attribute },
    BuiltinKeyword(RuleKind, usize),
    Kwargs,
}

impl From<RuleParam> for ParamInner {
    fn from(value: RuleParam) -> Self {
        Self::RuleParam(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TagParam {
    Keyword { name: Name, attr: Attribute },
    Kwargs,
}

impl From<TagParam> for ParamInner {
    fn from(value: TagParam) -> Self {
        Self::TagParam(value)
    }
}

impl Param {
    pub fn name(&self, db: &dyn Db) -> Option<Name> {
        match &self.0 {
            ParamInner::Param { func, index } => {
                let module = module(db, func.file(db));
                Some(module[func.params(db)[*index]].name().clone())
            }
            ParamInner::IntrinsicParam { parent, index } => {
                let param = &parent.params(db)[*index];

                param.name().cloned().or_else(|| {
                    Some(match param {
                        IntrinsicFunctionParam::Positional { .. } => {
                            Name::from_str(&format!("x{index}"))
                        }
                        IntrinsicFunctionParam::ArgsList { .. } => Name::new_inline("args"),
                        IntrinsicFunctionParam::KwargsDict => Name::new_inline("kwargs"),
                        IntrinsicFunctionParam::Keyword { .. } => unreachable!(),
                    })
                })
            }
            ParamInner::BuiltinParam { parent, index } => match &parent.params(db)[*index] {
                BuiltinFunctionParam::Simple { name, .. }
                | BuiltinFunctionParam::ArgsList { name, .. }
                | BuiltinFunctionParam::KwargsDict { name, .. } => Some(name.clone()),
            },
            ParamInner::RuleParam(RuleParam::Keyword { name, .. }) => Some(name.clone()),
            ParamInner::RuleParam(RuleParam::BuiltinKeyword(kind, index)) => Some(
                common_attributes_query(db)
                    .get(db, kind.clone(), *index)
                    .0
                    .clone(),
            ),
            ParamInner::RuleParam(RuleParam::Kwargs) => Some(Name::new_inline("kwargs")),
            ParamInner::ProviderParam { provider, index } => Some(match provider {
                Provider::Builtin(provider) => provider.params(db)[*index].name(),
                Provider::Custom(provider) => provider
                    .fields
                    .as_ref()
                    .expect("expected provider fields")
                    .fields[*index]
                    .name
                    .clone(),
            }),
            ParamInner::TagParam(TagParam::Keyword { name, .. }) => Some(name.clone()),
            ParamInner::TagParam(TagParam::Kwargs) => Some(Name::new_inline("kwargs")),
        }
    }

    pub fn doc(&self, db: &dyn Db) -> Option<String> {
        Some(match &self.0 {
            ParamInner::Param { func, index } => {
                let module = module(db, func.file(db));
                return module[func.params(db)[*index]]
                    .doc()
                    .map(ToString::to_string);
            }
            ParamInner::BuiltinParam { parent, index } => {
                parent.params(db)[*index].doc().to_string()
            }
            ParamInner::IntrinsicParam { .. } => return None,
            ParamInner::RuleParam(RuleParam::Keyword { attr, .. }) => {
                return attr.doc.map(|doc| doc.value(db).to_string());
            }
            ParamInner::RuleParam(RuleParam::BuiltinKeyword(kind, index)) => {
                return common_attributes_query(db)
                    .get(db, kind.clone(), *index)
                    .1
                    .doc
                    .as_ref()
                    .map(|doc| doc.value(db).to_string());
            }
            ParamInner::ProviderParam { provider, index } => match provider {
                Provider::Builtin(provider) => provider.params(db)[*index].doc().to_string(),
                Provider::Custom(provider) => {
                    return provider
                        .fields
                        .as_ref()
                        .expect("expected provider fields")
                        .fields[*index]
                        .doc
                        .as_ref()
                        .map(Box::to_string);
                }
            },
            ParamInner::TagParam(TagParam::Keyword { attr, .. }) => {
                return attr.doc.map(|doc| doc.value(db).to_string());
            }
            _ => return None,
        })
    }

    pub fn is_rule_or_tag_attr(&self) -> bool {
        matches!(self.0, ParamInner::RuleParam(_) | ParamInner::TagParam(_))
    }

    pub fn is_common_rule_attr(&self) -> bool {
        matches!(self.0, ParamInner::RuleParam(RuleParam::BuiltinKeyword(..)))
    }

    pub fn is_args_list(&self, db: &dyn Db) -> bool {
        match self.0 {
            // TODO(withered-magic): Handle lambda parameters.
            ParamInner::Param { func, index } => {
                let module = module(db, func.file(db));
                matches!(module[func.params(db)[index]], HirDefParam::ArgsList { .. })
            }
            ParamInner::IntrinsicParam { parent, index } => matches!(
                parent.params(db)[index],
                IntrinsicFunctionParam::ArgsList { .. }
            ),
            ParamInner::BuiltinParam { parent, index } => matches!(
                parent.params(db)[index],
                BuiltinFunctionParam::ArgsList { .. }
            ),
            _ => false,
        }
    }

    pub fn is_kwargs_dict(&self, db: &dyn Db) -> bool {
        match &self.0 {
            // TODO(withered-magic): Handle lambda parameters.
            ParamInner::Param { func, index } => {
                let module = module(db, func.file(db));
                matches!(
                    module[func.params(db)[*index]],
                    HirDefParam::KwargsDict { .. }
                )
            }
            ParamInner::IntrinsicParam { parent, index } => {
                matches!(
                    parent.params(db)[*index],
                    IntrinsicFunctionParam::KwargsDict
                )
            }
            ParamInner::BuiltinParam { parent, index } => matches!(
                parent.params(db)[*index],
                BuiltinFunctionParam::KwargsDict { .. }
            ),
            ParamInner::RuleParam(RuleParam::Kwargs) => true,
            ParamInner::TagParam(TagParam::Kwargs) => true,
            ParamInner::ProviderParam {
                provider: Provider::Builtin(provider),
                index,
            } => {
                matches!(
                    provider.params(db)[*index],
                    BuiltinFunctionParam::KwargsDict { .. }
                )
            }
            _ => false,
        }
    }

    pub fn syntax_node_ptr(&self, db: &dyn Db) -> Option<InFile<SyntaxNodePtr>> {
        match &self.0 {
            ParamInner::Param { func, index } => {
                let file = func.file(db);
                source_map(db, file)
                    .param_map_back
                    .get(&func.params(db)[*index])
                    .map(|ptr| InFile {
                        file,
                        value: ptr.syntax_node_ptr(),
                    })
            }
            ParamInner::RuleParam(RuleParam::Keyword { attr, .. })
            | ParamInner::TagParam(TagParam::Keyword { attr, .. }) => attr.source,
            _ => None,
        }
    }

    pub fn is_positional_only(&self, db: &dyn Db) -> bool {
        match self.0 {
            ParamInner::IntrinsicParam { parent, index } => matches!(
                parent.params(db)[index],
                IntrinsicFunctionParam::Positional { .. }
            ),
            _ => false,
        }
    }

    pub fn is_mandatory(&self, db: &dyn Db) -> bool {
        let common = common_attributes_query(db);
        match &self.0 {
            ParamInner::RuleParam(RuleParam::Keyword { attr, .. }) => attr.mandatory,
            ParamInner::RuleParam(RuleParam::BuiltinKeyword(kind, index)) => {
                common.get(db, kind.clone(), *index).1.mandatory
            }
            _ => false,
        }
    }

    pub fn default_value(&self, db: &dyn Db) -> Option<String> {
        let common = common_attributes_query(db);
        let attr = match &self.0 {
            ParamInner::Param { func, index } => {
                let file = func.file(db);
                let module = module(db, file);
                return match &module[func.params(db)[*index]] {
                    HirDefParam::Simple {
                        default: Some(default_expr),
                        ..
                    } => format_param_default(db, file, *default_expr),
                    _ => None,
                };
            }
            ParamInner::BuiltinParam { parent, index } => match &parent.params(db)[*index] {
                BuiltinFunctionParam::Simple { default_value, .. } => return default_value.clone(),
                _ => return None,
            },
            ParamInner::RuleParam(RuleParam::Keyword { attr, .. }) => attr,
            ParamInner::RuleParam(RuleParam::BuiltinKeyword(kind, index)) => {
                common.get(db, kind.clone(), *index).1
            }
            _ => return None,
        };

        attr.default_value.as_ref().and_then(|e| {
            Some(match e {
                Either::Left(ptr) => ptr
                    .value
                    .clone()
                    .try_to_node(&parse(db, ptr.file).syntax(db))?
                    .text()
                    .to_string(),
                Either::Right(s) => s.value(db).to_string(),
            })
        })
    }
}

enum ProviderParams<I1, I2> {
    Builtin(I1),
    Custom(I2),
}

impl<I1, I2> Iterator for ProviderParams<I1, I2>
where
    I1: Iterator<Item = (Param, Ty)>,
    I2: Iterator<Item = (Param, Ty)>,
{
    type Item = (Param, Ty);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Builtin(it) => it.next(),
            Self::Custom(it) => it.next(),
        }
    }
}

enum Params<I1, I2, I3, I4, I5, I6, I7, I8, I9> {
    Simple(I1),
    Intrinsic(I2),
    Builtin(I3),
    Rule(I4),
    Provider(ProviderParams<I5, I6>),
    Tag(I7),
    Macro(I8),
    Subrule(I9),
}

impl<I1, I2, I3, I4, I5, I6, I7, I8, I9> Iterator for Params<I1, I2, I3, I4, I5, I6, I7, I8, I9>
where
    I1: Iterator<Item = (Param, Ty)>,
    I2: Iterator<Item = (Param, Ty)>,
    I3: Iterator<Item = (Param, Ty)>,
    I4: Iterator<Item = (Param, Ty)>,
    I5: Iterator<Item = (Param, Ty)>,
    I6: Iterator<Item = (Param, Ty)>,
    I7: Iterator<Item = (Param, Ty)>,
    I8: Iterator<Item = (Param, Ty)>,
    I9: Iterator<Item = (Param, Ty)>,
{
    type Item = (Param, Ty);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Simple(it) => it.next(),
            Self::Intrinsic(it) => it.next(),
            Self::Builtin(it) => it.next(),
            Self::Rule(it) => it.next(),
            Self::Provider(it) => it.next(),
            Self::Tag(it) => it.next(),
            Self::Macro(it) => it.next(),
            Self::Subrule(it) => it.next(),
        }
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TyData {
    Attributes(RuleKind, Arc<RuleAttributes>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TyKind {
    /// An unbound variable, e.g. a variable without a corresponding
    /// declaration.
    Unbound,

    /// A value whose actual type is unknown. This is usually the
    /// result of failed type inference, e.g. calling an unbound
    /// function.
    Unknown,

    /// Similar to `Unknown`, but not necessarily the result of failed
    /// type inference.
    Any,

    /// Indicates that the corresponding expression will never be evaluated.
    Never,

    /// The type of the predefined `None` variable.
    None,

    /// A boolean.
    Bool(Option<bool>),

    /// A 64-bit integer.
    Int(Option<i64>),

    /// A 64-bit floating point number.
    Float,

    /// A UTF-8 encoded string.
    String(Option<InternedString>),

    /// The individual characters of a UTF-8 encoded string.
    StringElems,

    /// A series of bytes.
    Bytes,

    /// An iterable collection of bytes.
    BytesElems,

    /// A list type, e.g. `list[string]`
    List(Ty),

    /// A Bazel depset type, e.g. `depset[File]`
    Depset(Ty),

    /// A fixed-size collection of elements.
    Tuple(Tuple),

    /// A mapping of keys to values.
    Dict(Ty, Ty, Option<Arc<DictLiteral>>),

    /// An iterable and indexable sequence of numbers. Obtained from
    /// the `range()` function.
    Range,

    /// A user-defined function.
    Function(FunctionDef),

    /// A function predefined by the Starlark specification.
    IntrinsicFunction(IntrinsicFunction, Substitution),

    /// A function defined outside of the Starlark specification.
    /// For example, common Bazel functions like `genrule()`.
    BuiltinFunction(BuiltinFunction),

    /// A type defined outside of the Starlark specification.
    /// For example, common Bazel types like `Label`.
    BuiltinType(BuiltinType, Option<TyData>),

    /// A bound type variable, e.g. the argument to the `append()` method
    /// of the `list[int]` class.
    BoundVar(usize),

    /// A marker type that indicates some specific behavior, e.g. Sequence[T].
    Protocol(Protocol),

    /// A union of two or more types.
    Union(SmallVec<[Ty; 2]>),

    /// A Bazel struct (<https://bazel.build/rules/lib/builtins/struct>).
    /// Use this instead of the `struct` type defined in `builtin.pb`.
    Struct(Option<Struct>),

    /// A Bazel attribute (<https://bazel.build/rules/lib/builtins/Attribute.html>).
    /// Use this instead of the `Attribute` type defined in `builtin.pb`.
    Attribute(Option<Attribute>),

    /// A Bazel rule (<https://bazel.build/rules/lib/builtins/rule>).
    Rule(Rule),

    /// A Bazel provider (<https://bazel.build/rules/lib/builtins/Provider.html>).
    /// This is a callable that yields "provider instances".
    Provider(Provider),

    /// An instance of a Bazel provider.
    ProviderInstance(Provider),

    /// The raw constructor for a Bazel provider.
    ProviderRawConstructor(Name, Provider),

    /// A Bazel tag class.
    TagClass(Arc<TagClass>),

    /// A Bazel module extension.
    ModuleExtension(Arc<ModuleExtension>),

    /// A Bazel module extension proxy.
    ModuleExtensionProxy(Arc<ModuleExtension>),

    /// A Bazel tag (e.g. `maven.artifact()`).
    Tag(Arc<TagClass>),

    /// A Bazel target (<https://bazel.build/rules/lib/builtins/Target>).
    Target,

    /// A Bazel symbolic macro.
    Macro(Macro),

    /// A Bazel aspect.
    Aspect(Arc<Aspect>),

    /// A Bazel subrule.
    Subrule(Arc<Subrule>),
}

impl_internable!(TyKind);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Tuple {
    Simple(SmallVec<[Ty; 2]>),
    Variable(Ty),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AttributeKind {
    Bool,
    Int,
    IntList,
    Label,
    LabelKeyedStringDict,
    LabelList,
    LabelListDict,
    DormantLabel,
    DormantLabelList,
    Output,
    OutputList,
    String,
    StringDict,
    StringKeyedLabelDict,
    StringList,
    StringListDict,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Attribute {
    pub kind: AttributeKind,
    pub doc: Option<InternedString>,
    pub mandatory: bool,
    pub files: rules::FileAccess,
    pub default_value: Option<Either<InFile<SyntaxNodePtr>, InternedString>>,
    pub source: Option<InFile<SyntaxNodePtr>>,
}

impl Attribute {
    pub(crate) fn new(
        kind: AttributeKind,
        doc: Option<InternedString>,
        mandatory: bool,
        default_value: Option<Either<InFile<SyntaxNodePtr>, InternedString>>,
        source: Option<InFile<SyntaxNodePtr>>,
    ) -> Self {
        Self {
            kind,
            doc,
            mandatory,
            files: rules::FileAccess::default(),
            default_value,
            source,
        }
    }

    pub(crate) fn expected_ty(&self, db: &dyn Db) -> Ty {
        match self.kind {
            AttributeKind::Bool => Ty::bool(),
            AttributeKind::Int => Ty::int(),
            AttributeKind::IntList => Ty::list(Ty::int()),
            AttributeKind::String | AttributeKind::Output => Ty::string(),
            AttributeKind::Label | AttributeKind::DormantLabel => Ty::label(db),
            AttributeKind::StringDict => Ty::dict(Ty::string(), Ty::string(), None),
            AttributeKind::LabelKeyedStringDict => Ty::dict(Ty::label(db), Ty::string(), None),
            AttributeKind::StringKeyedLabelDict => Ty::dict(Ty::string(), Ty::label(db), None),
            AttributeKind::StringList | AttributeKind::OutputList => Ty::list(Ty::string()),
            AttributeKind::LabelList | AttributeKind::DormantLabelList => Ty::list(Ty::label(db)),
            AttributeKind::LabelListDict => Ty::dict(Ty::string(), Ty::list(Ty::label(db)), None),
            AttributeKind::StringListDict => Ty::dict(Ty::string(), Ty::list(Ty::string()), None),
        }
    }

    pub(crate) fn resolved_ty(&self, db: &dyn Db, rule_kind: &RuleKind) -> Ty {
        let resolved_label_ty = || match rule_kind {
            RuleKind::Build => Ty::target(),
            RuleKind::Repository => Ty::label(db),
        };

        match self.kind {
            AttributeKind::Bool => Ty::bool(),
            AttributeKind::Int => Ty::int(),
            AttributeKind::IntList => Ty::list(Ty::int()),
            AttributeKind::String => Ty::string(),
            AttributeKind::Label => resolved_label_ty(),
            AttributeKind::Output => Ty::unknown(),
            AttributeKind::StringDict => Ty::dict(Ty::string(), Ty::string(), None),
            AttributeKind::StringKeyedLabelDict => {
                Ty::dict(Ty::string(), resolved_label_ty(), None)
            }
            AttributeKind::LabelKeyedStringDict => {
                Ty::dict(resolved_label_ty(), Ty::string(), None)
            }
            AttributeKind::StringList => Ty::list(Ty::string()),
            AttributeKind::LabelList => Ty::list(resolved_label_ty()),
            AttributeKind::LabelListDict => {
                Ty::dict(Ty::string(), Ty::list(resolved_label_ty()), None)
            }
            AttributeKind::DormantLabel => resolved_label_ty(),
            AttributeKind::DormantLabelList => Ty::list(resolved_label_ty()),
            AttributeKind::OutputList => Ty::list(Ty::unknown()),
            AttributeKind::StringListDict => Ty::dict(Ty::string(), Ty::list(Ty::string()), None),
        }
    }
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
pub(crate) fn fallback_label_type(db: &dyn Db) -> BuiltinType {
    BuiltinType::new(
        db,
        Name::new_inline("Label"),
        vec![],
        vec![],
        String::new(),
        None,
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RuleKind {
    Build,
    Repository,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RuleAttributes {
    /// The actual attributes.
    /// `None` in the second element of the tuple means that the attribute
    /// *cannot* be specfied during an invocation of the corresponding macro.
    pub(crate) attrs: Vec<(Name, Option<Attribute>)>,
    /// The dict expression where these attributes were defined.
    pub(crate) expr: Option<InFile<ExprId>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Rule {
    pub(crate) kind: RuleKind,
    pub(crate) doc: Option<Box<str>>,
    pub(crate) attrs: Option<Arc<RuleAttributes>>,
}

impl Rule {
    pub(crate) fn attrs<'a>(
        &'a self,
        db: &'a dyn Db,
    ) -> impl Iterator<Item = (&'a Name, &'a Attribute)> {
        // This chaining is done to put the `name` attribute first.
        let common = common_attributes_query(db);
        let mut common_attrs = match self.kind {
            RuleKind::Build => common.build(db),
            RuleKind::Repository => common.repository(db),
        }
        .iter()
        .map(|(name, attr)| (name, attr));

        common_attrs
            .next()
            .into_iter()
            .chain(
                self.attrs
                    .as_ref()
                    .map(|attrs| {
                        attrs
                            .attrs
                            .iter()
                            .filter_map(|(name, attr)| attr.as_ref().map(|attr| (name, attr)))
                    })
                    .into_iter()
                    .flatten(),
            )
            .chain(common_attrs)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CustomProviderFields {
    pub(crate) fields: Box<[ProviderField]>,
    pub(crate) expr: Option<InFile<ExprId>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CustomProvider {
    pub(crate) origin: InFile<ExprId>,
    pub(crate) has_init: bool,
    pub(crate) name: Option<Name>,
    pub(crate) doc: Option<InternedString>,
    pub(crate) fields: Option<CustomProviderFields>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Provider {
    Builtin(BuiltinProvider),
    Custom(Arc<CustomProvider>),
}

impl Provider {
    pub(crate) fn name<'a>(&'a self, db: &'a dyn Db) -> Option<&'a Name> {
        match self {
            Self::Builtin(provider) => Some(provider.name(db)),
            Self::Custom(provider) => provider.name.as_ref(),
        }
    }

    pub(crate) fn doc(&self, db: &dyn Db) -> Option<String> {
        match self {
            Self::Builtin(provider) => Some(provider.doc(db).clone()),
            Self::Custom(provider) => provider.doc.map(|doc| doc.value(db).to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Struct {
    TransitionAttributes(Arc<RuleAttributes>),
    Inline {
        call_expr: InFile<ExprId>,
        fields: Box<[(Name, Ty)]>,
    },
    FieldSignature {
        ty: Ty,
        projection: Option<(Name, Arc<RuleAttributes>)>,
    },
    RuleAttributes {
        rule_kind: RuleKind,
        attrs: Arc<RuleAttributes>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TagClassData {
    pub(crate) name: Name,
    pub(crate) tag_class: Arc<TagClass>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ModuleExtension {
    pub(crate) doc: Option<Box<str>>,
    pub(crate) tag_classes: Option<Box<[TagClassData]>>,
    pub(crate) tag_classes_expr: Option<InFile<ExprId>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AttributeData {
    pub(crate) name: Name,
    pub(crate) attr: Attribute,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TagClass {
    pub(crate) attrs: Option<Box<[AttributeData]>>,
    pub(crate) doc: Option<InternedString>,
    pub(crate) attrs_expr: Option<InFile<ExprId>>,
}

impl TyKind {
    pub(crate) fn intern(self) -> Ty {
        Ty(Interned::new(self))
    }

    pub(crate) fn builtin_class(&self, db: &dyn Db) -> Option<IntrinsicClass> {
        let intrinsics = intrinsic_types(db);
        Some(match self {
            Self::String(_) => intrinsics.string_base_class(db),
            Self::Bytes => intrinsics.bytes_base_class(db),
            Self::List(_) => intrinsics.list_base_class(db),
            Self::Depset(_) => intrinsics.depset_base_class(db),
            Self::Dict(_, _, _) => intrinsics.dict_base_class(db),
            _ => return None,
        })
    }
}

/// A Bazel symbolic macro created by the `macro()` function.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Macro {
    /// Attributes defined in the `attrs` argument to the `macro()` function.
    pub(crate) attrs: Option<Arc<RuleAttributes>>,
    pub(crate) doc: Option<InternedString>,
    /// Disallowed attribute names inherited from a parent macro and not re-added.
    pub(crate) disallowed: Box<[Name]>,
}

impl Macro {
    pub(crate) fn attrs(&self) -> impl Iterator<Item = (&Name, &Attribute)> {
        self.attrs
            .as_ref()
            .map(|attrs| {
                attrs
                    .attrs
                    .iter()
                    .filter_map(|(name, attr)| attr.as_ref().map(|attr| (name, attr)))
            })
            .into_iter()
            .flatten()
    }

    pub(crate) fn disallowed_attrs(&self) -> impl Iterator<Item = &Name> {
        self.attrs
            .as_ref()
            .map(|attrs| {
                attrs
                    .attrs
                    .iter()
                    .filter_map(|(name, attr)| if attr.is_none() { Some(name) } else { None })
            })
            .into_iter()
            .flatten()
            .chain(self.disallowed.iter())
    }
}

/// A Bazel aspect created by the `aspect()` function.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Aspect {
    pub(crate) attrs: Option<Arc<RuleAttributes>>,
    pub(crate) doc: Option<InternedString>,
}

/// A Bazel subrule created by the `subrule()` function.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Subrule {
    pub(crate) implementation: Option<FunctionDef>,
    pub(crate) attrs: Option<Arc<RuleAttributes>>,
    pub(crate) doc: Option<InternedString>,
}

impl Subrule {
    pub(crate) fn has_attr(&self, name: &Name) -> bool {
        self.attrs
            .as_ref()
            .is_some_and(|attrs| attrs.attrs.iter().any(|(n, _)| n == name))
    }

    pub(crate) fn attr(&self, name: &Name) -> Option<&Attribute> {
        self.attrs.as_ref().and_then(|attrs| {
            attrs
                .attrs
                .iter()
                .find_map(|(n, attr)| (n == name).then_some(attr.as_ref()).flatten())
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProviderField {
    pub(crate) ty: Option<Ty>,
    pub(crate) name: Name,
    pub(crate) doc: Option<Box<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DictLiteral {
    pub(crate) expr: Option<InFile<ExprId>>,
    pub(crate) known_keys: Box<[(InternedString, Ty)]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binders {
    num_vars: usize,
    ty: Ty,
}

impl Binders {
    pub(crate) fn new(num_vars: usize, ty: Ty) -> Self {
        Self { num_vars, ty }
    }

    pub(crate) fn substitute(&self, subst: &Substitution) -> Ty {
        self.ty.substitute(&subst.args)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Substitution {
    pub(crate) args: SmallVec<[Ty; 2]>,
}

impl Substitution {
    pub(crate) fn new() -> Self {
        Self {
            args: Default::default(),
        }
    }

    pub(crate) fn new_identity(num_vars: usize) -> Self {
        let args = (0..num_vars)
            .map(|index| TyKind::BoundVar(index).intern())
            .collect();
        Self { args }
    }

    pub(crate) fn substitute(&self, args: &[Ty]) -> Self {
        let args = self.args.iter().map(|ty| ty.substitute(args)).collect();
        Self { args }
    }
}

/// A marker type indicating that a value fulfills some behavior.
/// For example, `list[int]` fulfills `Sequence[int]`. These types
/// are used mostly by builtins that might return values that fulfill
/// these behaviors but aren't known by the developer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Protocol {
    Iterable(Ty),
    Sequence(Ty),
    Callable,
}

#[derive(Default)]
pub struct GlobalContext {
    shared_state: Arc<SharedState>,
    cx: Mutex<InferenceMemo>,
    metrics: Arc<metrics::Counters>,
}

impl GlobalContext {
    pub fn new(options: InferenceOptions) -> Self {
        Self {
            shared_state: Arc::new(SharedState {
                options,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Old snapshots may still run after cancellation. Their results must
    /// never be visible to a reader of the new inputs.
    #[must_use]
    pub fn next_revision(&self) -> Self {
        Self {
            metrics: Arc::clone(&self.metrics),
            ..Self::new(self.shared_state.options.clone())
        }
    }

    pub fn inference_stats(&self) -> String {
        self.metrics.summary()
    }

    pub fn cancel(&self) -> CancelGuard<'_> {
        CancelGuard::new(self)
    }

    pub fn with_tcx<F, T>(&self, db: &dyn Db, mut f: F) -> T
    where
        F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
    {
        struct InTcxGuard(bool);
        impl Drop for InTcxGuard {
            fn drop(&mut self) {
                IN_TCX.with(|flag| flag.set(self.0));
            }
        }

        let started = std::time::Instant::now();
        let mut committed = self.cx.lock();
        let wait = started.elapsed();
        // Retain a single writer per revision. Taking ownership avoids cloning
        // the tables. On unwind, leave an empty memo for a safe cold retry.
        let mut cx = InferenceContext {
            memo: std::mem::take(&mut *committed),
            ..Default::default()
        };
        let prev = IN_TCX.with(|flag| flag.replace(true));
        let _guard = InTcxGuard(prev);
        let mut tcx = TyContext {
            db,
            cx: &mut cx,
            intrinsics: intrinsic_types(db),
            shared_state: Arc::clone(&self.shared_state),
        };
        tcx.unwind_if_cancelled();
        let result = f(&mut tcx);
        tcx.unwind_if_cancelled();
        cx.flush_diagnostics();
        self.metrics.record_query(wait, cx.stats);
        *committed = cx.memo;
        result
    }

    pub fn try_with_tcx<F, T>(&self, db: &dyn Db, f: F) -> Option<T>
    where
        F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
    {
        if IN_TCX.with(Cell::get) {
            return None;
        }
        Some(self.with_tcx(db, f))
    }
}

thread_local! {
    static IN_TCX: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn with_tcx<F, T>(db: &dyn Db, f: F) -> T
where
    F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
{
    db.gcx().with_tcx(db, f)
}

pub(crate) fn try_with_tcx<F, T>(db: &dyn Db, f: F) -> Option<T>
where
    F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
{
    db.gcx().try_with_tcx(db, f)
}

pub(crate) fn format_param_default(
    db: &dyn Db,
    file: File,
    default_expr: ExprId,
) -> Option<String> {
    let ptr = source_map(db, file).expr_map_back.get(&default_expr)?;
    let node = ptr
        .syntax_node_ptr()
        .try_to_node(&parse(db, file).syntax(db))?;
    let text = node.text().to_string();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('\n') && trimmed.len() <= 32 {
        Some(trimmed.to_string())
    } else {
        Some("...".to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CodeFlowCacheKey {
    file: File,
    execution_scope: ExecutionScopeId,
    name: Name,
    flow_node: FlowNodeId,
}

pub(crate) type SpecializedFuncKey = (InFile<StmtId>, SmallVec<[(usize, Ty); 4]>);

/// A file can accumulate diagnostics through hover before its first full check.
/// Only a completed check publishes an export summary, including for empty files.
#[derive(Default)]
struct FileInference {
    diagnostics: Arc<[Diagnostic]>,
    exports: Option<Arc<FxHashMap<Name, Ty>>>,
}

/// Completed results, valid only for this revision and its fixed options.
#[derive(Default)]
struct InferenceMemo {
    files: FxHashMap<File, FileInference>,
    termination: FxHashMap<termination::Key, bool>,
    specialization_counts: FxHashMap<InFile<StmtId>, usize>,
    resolved_load_stmts: FxHashMap<FileLoadStmt, Option<File>>,
    type_of_expr: FxHashMap<FileExprId, Ty>,
    type_of_load_item: FxHashMap<FileLoadItemId, Ty>,
    type_of_param: FxHashMap<FileParamId, Ty>,
    param_evidence: FxHashMap<FileParamId, crate::ParamEvidence>,
    func_ret_ty: FxHashMap<InFile<StmtId>, Ty>,
    specialized_func_ret_ty: FxHashMap<SpecializedFuncKey, Ty>,
    source_assign_done: FxHashSet<FileExprId>,
    flow_node_type_cache: FxHashMap<CodeFlowCacheKey, Option<Ty>>,
    definition_is_used: FxHashMap<InFile<Either<ExprId, StmtId>>, bool>,
}

/// The query owns the revision memo until it returns successfully. Cycle
/// sentinels, flow approximations and speculative bindings never outlive it.
#[derive(Default)]
pub(crate) struct InferenceContext {
    memo: InferenceMemo,
    pending: FxHashMap<File, Vec<Diagnostic>>,
    active_termination: FxHashSet<termination::Key>,
    stats: metrics::QueryStats,
    specialized_params: SmallVec<[FileParamId; 4]>,
    load_resolution_stack: Vec<(File, LoadStmt)>,
    active_params: FxHashSet<FileParamId>,
    active_func_ret_ty: FxHashSet<InFile<StmtId>>,
    active_lambda_ret_ty: FxHashSet<InFile<ExprId>>,
    specialization_depth: usize,
    source_assign_in_progress: FxHashSet<FileExprId>,
    active_container_refinements: FxHashSet<FileExprId>,
    flow_node_in_progress: FxHashMap<CodeFlowCacheKey, Ty>,
}

impl InferenceContext {
    fn flush_diagnostics(&mut self) {
        for (file, pending) in self.pending.drain() {
            let result = self.memo.files.entry(file).or_default();
            if result.diagnostics.is_empty() {
                result.diagnostics = pending.into();
            } else {
                let mut all = result.diagnostics.to_vec();
                all.extend(pending);
                result.diagnostics = all.into();
            }
        }
    }
}

pub struct CancelGuard<'a> {
    gcx: &'a GlobalContext,
    cx: &'a Mutex<InferenceMemo>,
}

impl<'a> CancelGuard<'a> {
    fn new(gcx: &'a GlobalContext) -> Self {
        gcx.shared_state.cancelled.store(true);
        Self { gcx, cx: &gcx.cx }
    }
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        let mut cx = self.cx.lock();
        self.gcx.shared_state.cancelled.store(false);
        *cx = Default::default();
    }
}

pub struct TyContext<'a> {
    db: &'a dyn Db,
    cx: &'a mut InferenceContext,
    intrinsics: Intrinsics,
    shared_state: Arc<SharedState>,
}

struct TypeRefResolver<'a, 'b> {
    db: &'a dyn Db,
    context: Option<(&'a mut TyContext<'b>, InFile<StmtId>)>,
    errors: Vec<String>,
}

impl TypeRefResolver<'_, '_> {
    fn resolve_type_ref(mut self, type_ref: &TypeRef) -> (Ty, Vec<String>) {
        let ty = self.resolve_type_ref_inner(type_ref);
        (ty, self.errors)
    }

    fn resolve_type_ref_inner(&mut self, type_ref: &TypeRef) -> Ty {
        let types = intrinsic_types(self.db).types(self.db);
        // TODO(withered-magic): Need to resolve based on the dialect, but unclear how
        // to get that information from things like the `DisplayWithDb` impl for `TyKind`.
        match type_ref {
            TypeRef::Name(name, args) => self.resolve_path([name].into_iter(), args.as_deref()),
            TypeRef::Path(segments, args) => self.resolve_path(segments.iter(), args.as_deref()),
            TypeRef::Union(args) => Ty::union(
                args.iter()
                    .map(|type_ref| self.resolve_type_ref_inner(type_ref)),
            ),
            TypeRef::Provider(provider) => TyKind::Provider(Provider::Builtin(*provider)).intern(),
            TypeRef::Ellipsis => {
                // We handle ellipsis types only while processing tuples above, any other occurrences of
                // ellipsis types are invalid.
                self.errors
                    .push("\"...\" is not allowed in this context".to_string());
                types.unknown.clone()
            }
            TypeRef::Unknown => types.unknown.clone(),
        }
    }

    fn resolve_segments<'c>(
        &mut self,
        db: &dyn Db,
        name: &Name,
        mut next: &'c Name,
        mut segments: impl Iterator<Item = &'c Name>,
    ) -> Option<Ty> {
        let (tcx, usage) = self.context.as_mut()?;
        let mut ty = tcx.infer_name(usage.file, name, usage.value)?;
        loop {
            ty = ty
                .fields(db)
                .and_then(|mut fields| fields.find(|(field, _ty)| field.name(db).eq(next)))
                .map(|(_field, ty)| ty)?;
            next = match segments.next() {
                Some(next) => next,
                None => break,
            }
        }
        match ty.kind() {
            TyKind::Provider(provider) => Some(TyKind::ProviderInstance(provider.clone()).intern()),
            _ => None,
        }
    }

    fn resolve_path<'c>(
        &mut self,
        mut segments: impl Iterator<Item = &'c Name>,
        args: Option<&[TypeRef]>,
    ) -> Ty {
        let types = intrinsic_types(self.db).types(self.db);
        let builtin_types = builtin_types(self.db);
        let Some(name) = segments.next() else {
            return types.unknown.clone();
        };

        if let Some(next) = segments.next() {
            return self
                .resolve_segments(self.db, name, next, segments)
                .unwrap_or_else(|| types.unknown.clone());
        }

        // If `usage` was passed, try to resolve as a custom provider defined in the corresponding scope.
        if let Some((tcx, usage)) = &mut self.context
            && let Some(ty) = tcx.infer_name(usage.file, name, usage.value)
            && let TyKind::Provider(provider) = ty.kind()
        {
            return TyKind::ProviderInstance(provider.clone()).intern();
        }

        match name.as_str() {
            "Any"
            | "any"
            | "Object"
            | "object"
            | "anything"
            | "Info"
            | "NativeInfo"
            | "Provider"
            | "provider"
            | "unbound"
            | "NativeComputedDefault"
            | "StarlarkValue"
            | "StarlarkAspectPropagationRuleApi"
            | "Variables"
            | "LtoCompilationContext"
            | "AnalysisFailureInfo"
            | "CcSharedLibraryHintInfo"
            | "CcSharedLibraryInfo"
            | "android_common"
            | "proto_common_do_not_use"
            | "py_internal"
            | "exec_group"
            | "bazel_module_tag"
            | "module_extension_proxy"
            | "tag_class"
            | "module_extension"
            | "repository_rule"
            | "aspect"
            | "subrule" => types.any.clone(),
            "Attribute" => TyKind::Attribute(None).intern(),
            "Unknown" | "unknown" => types.unknown.clone(),
            "None" | "NoneType" => types.none.clone(),
            "bool" => types.bool.clone(),
            "int" => types.int.clone(),
            "float" => types.float.clone(),
            "string" | "str" => types.string.clone(),
            "bytes" => types.bytes.clone(),
            "list" => self.resolve_single_arg_type_constructor(args, TyKind::List),
            "depset" | "Depset" => self.resolve_single_arg_type_constructor(args, TyKind::Depset),
            "dict" => {
                args.as_ref()
                    .and_then(|args| {
                        let mut args = args.iter();
                        match (args.next(), args.next()) {
                            (Some(key_ty), Some(value_ty)) => Some(TyKind::Dict(
                                self.resolve_type_ref_inner(key_ty),
                                self.resolve_type_ref_inner(value_ty),
                                None,
                            )),
                            _ => None,
                        }
                    })
                    .unwrap_or_else(|| TyKind::Dict(types.any.clone(), types.any.clone(), None))
            }
            .intern(),
            "range" => types.range.clone(),
            "Iterable" | "iterable" => self.resolve_single_arg_protocol(args, Protocol::Iterable),
            "Sequence" | "sequence" => self.resolve_single_arg_protocol(args, Protocol::Sequence),
            "Union" | "union" => Ty::union(
                args.iter()
                    .flat_map(|args| args.iter())
                    .map(|type_ref| self.resolve_type_ref_inner(type_ref)),
            ),
            "Optional" => {
                let inner = self.resolve_single_arg_type_constructor(args, |ty| ty.kind().clone());
                Ty::union([inner, types.none.clone()].into_iter())
            }
            "rule" => TyKind::Rule(Rule {
                kind: RuleKind::Build,
                doc: None,
                attrs: None,
            })
            .intern(),
            "macro" => TyKind::Macro(Macro {
                attrs: None,
                doc: None,
                disallowed: Box::new([]),
            })
            .intern(),
            "callable" | "Callable" | "function" => TyKind::Protocol(Protocol::Callable).intern(),
            "struct" | "structure" => self.resolve_single_arg_type_constructor(args, |ty| {
                TyKind::Struct(Some(Struct::FieldSignature {
                    ty,
                    projection: None,
                }))
            }),
            "Target" => TyKind::Target.intern(),
            "tuple" => match args.as_ref() {
                Some(args) => {
                    // Handle variable tuples directly. The ellipsis type `...` is valid only when
                    // it is the second of exactly two type arguments.
                    if args.len() == 2 && args[1] == TypeRef::Ellipsis {
                        TyKind::Tuple(Tuple::Variable(self.resolve_type_ref_inner(&args[0])))
                            .intern()
                    } else {
                        TyKind::Tuple(Tuple::Simple(
                            args.iter()
                                .map(|type_ref| self.resolve_type_ref_inner(type_ref))
                                .collect(),
                        ))
                        .intern()
                    }
                }
                None => TyKind::Tuple(Tuple::Variable(Ty::unknown())).intern(),
            },
            name => {
                if let Some(ty) = builtin_types.types(self.db).get(name).cloned() {
                    ty
                } else if name == "transition" {
                    // Older builtin sets may omit this type. Keep their permissive fallback.
                    types.any.clone()
                } else {
                    self.errors.push(format!("Unknown type \"{name}\""));
                    types.unknown.clone()
                }
            }
        }
    }

    fn resolve_single_arg_protocol(
        &mut self,
        args: Option<&[TypeRef]>,
        f: fn(Ty) -> Protocol,
    ) -> Ty {
        self.resolve_single_arg_type_constructor(args, |ty| TyKind::Protocol(f(ty)))
    }

    fn resolve_single_arg_type_constructor(
        &mut self,
        args: Option<&[TypeRef]>,
        f: impl Fn(Ty) -> TyKind,
    ) -> Ty {
        let arg = if let Some(args) = args {
            let mut args = args.iter();
            match (args.next(), args.next()) {
                (Some(first), second) => {
                    if second.is_some() {
                        self.errors
                            .push("Expected exactly one type argument".to_string());
                    }
                    self.resolve_type_ref_inner(first)
                }
                _ => Ty::unknown(),
            }
        } else {
            Ty::unknown()
        };

        f(arg).intern()
    }
}

pub(crate) fn resolve_type_ref(
    tcx: &mut TyContext<'_>,
    type_ref: &TypeRef,
    usage: Option<InFile<StmtId>>,
) -> (Ty, Vec<String>) {
    TypeRefResolver {
        db: tcx.db,
        context: usage.map(|usage| (tcx, usage)),
        errors: vec![],
    }
    .resolve_type_ref(type_ref)
}

pub(crate) fn resolve_type_ref_opt(
    tcx: &mut TyContext<'_>,
    type_ref: Option<TypeRef>,
    usage: Option<InFile<StmtId>>,
) -> Ty {
    type_ref.map_or_else(Ty::unknown, |type_ref| {
        resolve_type_ref(tcx, &type_ref, usage).0
    })
}

pub(crate) fn resolve_builtin_type_ref(db: &dyn Db, type_ref: &TypeRef) -> (Ty, Vec<String>) {
    TypeRefResolver {
        db,
        context: None,
        errors: vec![],
    }
    .resolve_type_ref(type_ref)
}

pub(crate) fn resolve_builtin_type_ref_opt(db: &dyn Db, type_ref: Option<TypeRef>) -> Ty {
    type_ref.map_or_else(Ty::unknown, |type_ref| {
        resolve_builtin_type_ref(db, &type_ref).0
    })
}

// TODO(withered-magic): This function currently assumes that all types are covariant in their arguments.
pub(crate) fn assign_tys(db: &dyn Db, source: &Ty, target: &Ty) -> bool {
    use Protocol::*;

    match (source.kind(), target.kind()) {
        // A non-returning expression produces no incompatible value. Missing
        // evidence on its own cannot prove an assignment invalid either.
        (TyKind::Never | TyKind::Any | TyKind::Unknown, _) | (_, TyKind::Any | TyKind::Unknown) => {
            true
        }
        (TyKind::Depset(source), TyKind::Depset(target)) => assign_tys(db, source, target),
        (
            TyKind::List(source),
            TyKind::List(target) | TyKind::Protocol(Iterable(target) | Sequence(target)),
        )
        | (TyKind::Protocol(Sequence(source)), TyKind::List(target)) => {
            assign_tys(db, source, target)
        }
        (
            TyKind::Tuple(tuple),
            TyKind::Protocol(Iterable(target) | Sequence(target))
            | TyKind::Tuple(Tuple::Variable(target)),
        ) => match tuple {
            Tuple::Simple(sources) => sources.iter().all(|source| assign_tys(db, source, target)),
            Tuple::Variable(source) => assign_tys(db, source, target),
        },
        (TyKind::Tuple(Tuple::Simple(sources)), TyKind::Tuple(Tuple::Simple(targets))) => {
            sources.len() == targets.len()
                && sources
                    .iter()
                    .zip(targets.iter())
                    .all(|(source, target)| assign_tys(db, source, target))
        }
        (TyKind::Protocol(source), TyKind::Protocol(target)) => match &(source, target) {
            (Iterable(source) | Sequence(source), Iterable(target))
            | (Sequence(source), Sequence(target)) => assign_tys(db, source, target),
            (Callable, Callable) => true,
            _ => false,
        },
        (TyKind::Dict(key_source, value_source, _), TyKind::Dict(key_target, value_target, _)) => {
            assign_tys(db, key_source, key_target) && assign_tys(db, value_source, value_target)
        }
        (TyKind::String(_), TyKind::BuiltinType(ty, _))
        | (TyKind::BuiltinType(ty, _), TyKind::String(_))
            if ty.name(db).as_str() == "Label" =>
        {
            true
        }
        // Bazel accepts integers in boolean positions (e.g. `testonly = 1`).
        // Treat literal 0/1 as assignable to `bool` to match Starlark behavior.
        (TyKind::Int(Some(value)), TyKind::Bool(_)) if *value == 0 || *value == 1 => true,
        // A source union can produce any of its arms. Each needs to fit the
        // destination, but different arms can match different alternatives.
        (TyKind::Union(tys), target_kind) => {
            let compatible = |source: &Ty| assign_tys(db, source, target);
            if matches!(target_kind, TyKind::Union(_))
                || db.gcx().shared_state.options.preview_diagnostics
            {
                tys.iter().all(compatible)
            } else {
                // Retain legacy scalar checks outside the diagnostics preview.
                tys.iter().any(compatible)
            }
        }
        (_, TyKind::Union(tys)) => tys.iter().any(|target| assign_tys(db, source, target)),
        (TyKind::Rule(_) | TyKind::BuiltinFunction(_), TyKind::Rule(_))
        | (TyKind::Macro(_), TyKind::Macro(_))
        | (
            TyKind::Function(_)
            | TyKind::BuiltinFunction(_)
            | TyKind::IntrinsicFunction(_, _)
            | TyKind::Rule(_)
            | TyKind::Macro(_)
            | TyKind::Provider(_)
            | TyKind::ProviderRawConstructor(_, _)
            | TyKind::Tag(_)
            | TyKind::Subrule(_),
            TyKind::Protocol(Callable),
        ) => true,
        (
            TyKind::ProviderInstance(Provider::Custom(source)),
            TyKind::ProviderInstance(Provider::Custom(target)),
        ) => source.origin == target.origin,
        (TyKind::BuiltinType(source, _), TyKind::BuiltinType(target, _)) => source == target,
        (TyKind::String(_), TyKind::String(_))
        | (TyKind::Attribute(_), TyKind::Attribute(_))
        | (TyKind::Struct(_), TyKind::Struct(_))
        | (TyKind::Bool(_), TyKind::Bool(_))
        | (TyKind::Int(_), TyKind::Int(_)) => true,
        (source, target) => source == target,
    }
}

#[cfg(test)]
mod session_tests;
