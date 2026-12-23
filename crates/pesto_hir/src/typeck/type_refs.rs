//! Parsed type references and their resolution against builtins or a source scope.

use std::fmt::Write;

use pesto_common::InFile;
use smallvec::SmallVec;

use super::Macro;
use super::Protocol;
use super::Provider;
use super::Rule;
use super::RuleKind;
use super::Struct;
use super::Tuple;
use super::Ty;
use super::TyContext;
use super::TyKind;
use crate::Db;
use crate::Name;
use crate::def::StmtId;
use crate::typeck::builtins::BuiltinProvider;
use crate::typeck::builtins::builtin_types;
use crate::typeck::intrinsics::intrinsic_types;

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
            TypeRef::Name(name, args) => {
                self.resolve_path(std::slice::from_ref(name), args.as_deref())
            }
            TypeRef::Path(segments, args) => self.resolve_path(segments, args.as_deref()),
            TypeRef::Union(args) => Ty::union(
                args.iter()
                    .map(|type_ref| self.resolve_type_ref_inner(type_ref)),
            ),
            TypeRef::Provider(provider) => TyKind::Provider(Provider::Builtin(*provider)).intern(),
            TypeRef::Ellipsis => {
                // Only tuple[T, ...] consumes an ellipsis before reaching this point.
                self.errors
                    .push("\"...\" is not allowed in this context".to_string());
                types.unknown.clone()
            }
            TypeRef::Unknown => types.unknown.clone(),
        }
    }

    fn resolve_provider(&mut self, name: &Name, segments: &[Name]) -> Option<Ty> {
        let (tcx, usage) = self.context.as_mut()?;
        let mut ty = tcx.infer_name(usage.file, name, usage.value)?;
        for segment in segments {
            let (_, member) = ty
                .fields(self.db)?
                .find(|(field, _)| field.name(self.db).eq(segment))?;
            ty = member;
        }
        match ty.kind() {
            TyKind::Provider(provider) => Some(TyKind::ProviderInstance(provider.clone()).intern()),
            _ => None,
        }
    }

    fn resolve_path(&mut self, segments: &[Name], args: Option<&[TypeRef]>) -> Ty {
        let types = intrinsic_types(self.db).types(self.db);
        let Some((name, tail)) = segments.split_first() else {
            return types.unknown.clone();
        };
        // A provider in the source scope takes precedence over a builtin.
        // Qualified paths may only resolve through that scope.
        if let Some(ty) = self.resolve_provider(name, tail) {
            return ty;
        }
        if !tail.is_empty() {
            return types.unknown.clone();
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
            "list" => Ty::list(self.single_argument(args)),
            "depset" | "Depset" => Ty::depset(self.single_argument(args)),
            "dict" => match args {
                Some([key, value, ..]) => Ty::dict(
                    self.resolve_type_ref_inner(key),
                    self.resolve_type_ref_inner(value),
                    None,
                ),
                _ => Ty::dict(types.any.clone(), types.any.clone(), None),
            },
            "range" => types.range.clone(),
            "Iterable" | "iterable" => {
                TyKind::Protocol(Protocol::Iterable(self.single_argument(args))).intern()
            }
            "Sequence" | "sequence" => {
                TyKind::Protocol(Protocol::Sequence(self.single_argument(args))).intern()
            }
            "Union" | "union" => Ty::union(
                args.iter()
                    .flat_map(|args| args.iter())
                    .map(|type_ref| self.resolve_type_ref_inner(type_ref)),
            ),
            "Optional" => {
                let inner = self.single_argument(args);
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
            "struct" | "structure" => TyKind::Struct(Some(Struct::FieldSignature {
                ty: self.single_argument(args),
                projection: None,
            }))
            .intern(),
            "Target" => TyKind::Target.intern(),
            "tuple" => TyKind::Tuple(match args {
                Some([item, TypeRef::Ellipsis]) => {
                    Tuple::Variable(self.resolve_type_ref_inner(item))
                }
                Some(args) => Tuple::Simple(
                    args.iter()
                        .map(|item| self.resolve_type_ref_inner(item))
                        .collect(),
                ),
                None => Tuple::Variable(Ty::unknown()),
            })
            .intern(),
            name => {
                if let Some(ty) = builtin_types(self.db).types(self.db).get(name).cloned() {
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

    fn single_argument(&mut self, args: Option<&[TypeRef]>) -> Ty {
        let Some([first, rest @ ..]) = args else {
            return Ty::unknown();
        };
        if !rest.is_empty() {
            self.errors
                .push("Expected exactly one type argument".to_string());
        }
        self.resolve_type_ref_inner(first)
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
