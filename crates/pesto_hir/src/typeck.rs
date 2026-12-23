//! Core type representation, normalization and assignment compatibility.
//! Query state lives in `session`, source annotations in `type_refs`, and
//! member and callable projections in `fields` and `params`.

use std::sync::Arc;

use either::Either;
use pesto_common::InFile;
use pesto_intern::Interned;
use pesto_intern::impl_internable;
use pesto_syntax::ast::SyntaxNodePtr;
use smallvec::SmallVec;
use smallvec::smallvec;

pub(crate) use self::fields::Field;
pub(crate) use self::fields::FieldInner;
pub(crate) use self::params::RuleParam;
pub(crate) use self::params::TagParam;
pub(crate) use self::params::format_param_default;
pub use self::session::Cancelled;
pub(crate) use self::session::CodeFlowCacheKey;
pub(crate) use self::session::FileExprId;
pub(crate) use self::session::FileLoadItemId;
pub(crate) use self::session::FileLoadStmt;
pub(crate) use self::session::FileParamId;
pub use self::session::GlobalContext;
pub(crate) use self::session::InferenceContext;
use self::session::InferenceMemo;
pub use self::session::InferenceOptions;
pub use self::session::TyContext;
pub(crate) use self::session::try_with_tcx;
pub(crate) use self::session::with_tcx;
pub(crate) use self::type_refs::FunctionTypeRef;
pub(crate) use self::type_refs::TypeRef;
pub(crate) use self::type_refs::resolve_builtin_type_ref;
pub(crate) use self::type_refs::resolve_builtin_type_ref_opt;
pub(crate) use self::type_refs::resolve_type_ref;
pub(crate) use self::type_refs::resolve_type_ref_opt;
use crate::Db;
use crate::Name;
use crate::def::ExprId;
use crate::def::InternedString;
use crate::def::scope::FunctionDef;
use crate::typeck::builtins::BuiltinFunction;
use crate::typeck::builtins::BuiltinProvider;
use crate::typeck::builtins::BuiltinType;
use crate::typeck::builtins::builtin_types;
use crate::typeck::builtins::common_attributes_query;
use crate::typeck::intrinsics::IntrinsicClass;
use crate::typeck::intrinsics::IntrinsicFunction;
use crate::typeck::intrinsics::intrinsic_types;

pub(crate) mod builtins;
mod call;
pub(crate) mod evidence;
mod fields;
mod infer;
pub(crate) mod intrinsics;
mod metrics;
mod params;
mod rules;
mod session;
mod termination;
mod type_refs;

#[cfg(test)]
mod projection_tests;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ty(Interned<TyKind>);

impl Ty {
    pub(crate) fn kind(&self) -> &TyKind {
        &self.0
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
        // that they store for declarations does not affect equality.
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

impl RuleKind {
    fn common_attrs<'a>(&self, db: &'a dyn Db) -> &'a [(Name, Attribute)] {
        let common = common_attributes_query(db);
        match self {
            Self::Build => common.build(db),
            Self::Repository => common.repository(db),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RuleAttributes {
    /// The actual attributes.
    /// `None` in the second element of the tuple means that the attribute
    /// *cannot* be specified during an invocation of the corresponding macro.
    pub(crate) attrs: Vec<(Name, Option<Attribute>)>,
    /// The dict expression where these attributes were defined.
    pub(crate) expr: Option<InFile<ExprId>>,
}

impl RuleAttributes {
    fn declared(&self) -> impl Iterator<Item = (&Name, &Attribute)> {
        self.attrs
            .iter()
            .filter_map(|(name, attr)| Some((name, attr.as_ref()?)))
    }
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
        let mut common_attrs = self
            .kind
            .common_attrs(db)
            .iter()
            .map(|(name, attr)| (name, attr));

        common_attrs
            .next()
            .into_iter()
            .chain(self.attrs.iter().flat_map(|attrs| attrs.declared()))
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
        self.attrs.iter().flat_map(|attrs| attrs.declared())
    }

    pub(crate) fn disallowed_attrs(&self) -> impl Iterator<Item = &Name> {
        self.attrs
            .iter()
            .flat_map(|attrs| &attrs.attrs)
            .filter_map(|(name, attr)| attr.is_none().then_some(name))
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
            if matches!(target_kind, TyKind::Union(_)) || db.gcx().options().preview_diagnostics {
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
