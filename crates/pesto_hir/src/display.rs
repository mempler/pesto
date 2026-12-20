use std::fmt::Display;
use std::fmt::Write;
use std::fmt::{self};

use crate::def::Param as HirDefParam;
use crate::module;
use crate::typeck::builtins::BuiltinFunctionParam;
use crate::typeck::format_param_default;
use crate::typeck::intrinsics::IntrinsicFunctionParam;
use crate::typeck::resolve_builtin_type_ref_opt;
use crate::typeck::try_with_tcx;
use crate::typeck::Protocol;
use crate::typeck::RuleKind;
use crate::typeck::Tuple;
use crate::typeck::TyKind;
use crate::Db;
use crate::Name;
use crate::Ty;
use crate::Type;

pub trait DisplayWithDb {
    fn fmt(&self, db: &dyn Db, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    fn fmt_alt(&self, db: &dyn Db, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    fn display<'a>(&'a self, db: &'a dyn Db) -> DisplayWithDbWrapper<'a, Self> {
        DisplayWithDbWrapper {
            db,
            item: self,
            alt: false,
        }
    }
}

pub fn delimited<D: DisplayWithDb>(
    db: &dyn Db,
    f: &mut fmt::Formatter,
    args: &[D],
    delimiter: &str,
) -> fmt::Result {
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            f.write_str(delimiter)?;
        }
        arg.display(db).fmt(f)?;
    }

    Ok(())
}

pub struct DisplayWithDbWrapper<'a, T: DisplayWithDb + ?Sized> {
    db: &'a dyn Db,
    item: &'a T,
    alt: bool,
}

impl<'a, T: DisplayWithDb> DisplayWithDbWrapper<'a, T> {
    pub fn alt(self) -> Self {
        Self {
            db: self.db,
            item: self.item,
            alt: true,
        }
    }
}

impl<'a, T: DisplayWithDb> fmt::Display for DisplayWithDbWrapper<'a, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.alt {
            self.item.fmt_alt(self.db, f)
        } else {
            self.item.fmt(self.db, f)
        }
    }
}

impl DisplayWithDb for Ty {
    fn fmt(&self, db: &dyn Db, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        self.kind().fmt(db, f)
    }

    fn fmt_alt(&self, db: &dyn Db, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt_alt(db, f)
    }
}

impl DisplayWithDb for Type {
    fn fmt(&self, db: &dyn Db, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.ty.fmt(db, f)
    }

    fn fmt_alt(&self, db: &dyn Db, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.ty.fmt_alt(db, f)
    }
}

impl DisplayWithDb for TyKind {
    fn fmt(&self, db: &dyn Db, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            TyKind::Unbound => "Unbound",
            TyKind::Unknown => "Unknown",
            TyKind::Any => "Any",
            TyKind::Never => "Never",
            TyKind::None => "None",
            TyKind::Bool(Some(b)) => {
                f.write_str("Literal[")?;
                f.write_str(if *b { "True" } else { "False" })?;
                return f.write_char(']');
            }
            TyKind::Bool(None) => "bool",
            TyKind::Int(Some(x)) => return write!(f, "Literal[{}]", x),
            TyKind::Int(None) => "int",
            TyKind::Float => "float",
            TyKind::String(Some(s)) => return write!(f, "Literal[{:?}]", s.value(db)),
            TyKind::String(None) => "string",
            TyKind::StringElems => "string.elems",
            TyKind::Bytes => "bytes",
            TyKind::BytesElems => "bytes.elems",
            TyKind::List(ty) => {
                f.write_str("list[")?;
                ty.fmt(db, f)?;
                return f.write_char(']');
            }
            TyKind::Depset(ty) => {
                f.write_str("depset[")?;
                ty.fmt(db, f)?;
                return f.write_char(']');
            }
            TyKind::Tuple(tuple) => {
                f.write_str("tuple[")?;
                match tuple {
                    Tuple::Simple(tys) => {
                        delimited(db, f, tys, ", ")?;
                    }
                    Tuple::Variable(ty) => {
                        ty.fmt(db, f)?;
                        f.write_str(", ...")?;
                    }
                }
                return f.write_char(']');
            }
            TyKind::Dict(key_ty, value_ty, _) => {
                f.write_str("dict[")?;
                key_ty.fmt(db, f)?;
                f.write_str(", ")?;
                value_ty.fmt(db, f)?;
                return f.write_char(']');
            }
            TyKind::Range => "range",
            TyKind::Function(def) => {
                let file = def.func().file(db);
                let module = module(db, file);
                let param_ids = def.func().params(db);
                let (param_tys, ret_ty) = try_with_tcx(db, |tcx| {
                    let param_tys: Vec<Ty> = param_ids
                        .iter()
                        .map(|param| tcx.infer_param(file, *param))
                        .collect();
                    let ret_ty = tcx.infer_func_ret_ty(def);
                    (param_tys, ret_ty)
                })
                .unwrap_or_else(|| {
                    let param_tys = param_ids
                        .iter()
                        .map(|param| resolve_builtin_type_ref_opt(db, module[*param].type_ref()))
                        .collect();
                    let ret_ty = resolve_builtin_type_ref_opt(db, def.func().ret_type_ref(db));
                    (param_tys, ret_ty)
                });

                write!(f, "def {}(", def.func().name(db).as_str())?;
                for (i, (param_id, param_ty)) in param_ids.iter().zip(param_tys.iter()).enumerate()
                {
                    if i > 0 {
                        f.write_str(", ")?;
                    }

                    match &module[*param_id] {
                        HirDefParam::Simple {
                            name,
                            default,
                            type_ref,
                            ..
                        } => {
                            f.write_str(name.as_str())?;
                            if type_ref.is_some() || !param_ty.is_unknown() {
                                f.write_str(": ")?;
                                param_ty.fmt(db, f)?;
                            }
                            if let Some(default_expr) = default {
                                if let Some(default_str) =
                                    format_param_default(db, file, *default_expr)
                                {
                                    f.write_str(" = ")?;
                                    f.write_str(&default_str)?;
                                }
                            }
                        }
                        HirDefParam::ArgsList { name, type_ref, .. } => {
                            f.write_char('*')?;
                            if !name.is_missing() {
                                f.write_str(name.as_str())?;
                                let elem_ty = match param_ty.kind() {
                                    TyKind::Tuple(Tuple::Variable(ty)) => ty,
                                    _ => param_ty,
                                };
                                if type_ref.is_some() || !elem_ty.is_unknown() {
                                    f.write_str(": ")?;
                                    elem_ty.fmt(db, f)?;
                                }
                            }
                        }
                        HirDefParam::KwargsDict { name, type_ref, .. } => {
                            f.write_str("**")?;
                            if !name.is_missing() {
                                f.write_str(name.as_str())?;
                                let val_ty = match param_ty.kind() {
                                    TyKind::Dict(_, ty, _) => ty,
                                    _ => param_ty,
                                };
                                if type_ref.is_some() || !val_ty.is_unknown() {
                                    f.write_str(": ")?;
                                    val_ty.fmt(db, f)?;
                                }
                            }
                        }
                    }
                }
                f.write_str(") -> ")?;
                return ret_ty.fmt(db, f);
            }
            TyKind::IntrinsicFunction(func, subst) => {
                write!(f, "def {}(", func.name(db).as_str())?;
                for (i, param) in func.params(db).iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    match param {
                        IntrinsicFunctionParam::Positional { ty, optional } => {
                            write!(f, "x{}: ", i)?;
                            ty.substitute(&subst.args).fmt(db, f)?;
                            if *optional {
                                f.write_str(" = None")?;
                            }
                        }
                        IntrinsicFunctionParam::Keyword { name, ty, .. } => {
                            f.write_str(name.as_str())?;
                            f.write_str(": ")?;
                            ty.substitute(&subst.args).fmt(db, f)?;
                            f.write_str(" = None")?;
                        }
                        IntrinsicFunctionParam::ArgsList { ty } => {
                            f.write_str("*args: ")?;
                            ty.substitute(&subst.args).fmt(db, f)?;
                        }
                        IntrinsicFunctionParam::KwargsDict => {
                            f.write_str("**kwargs")?;
                        }
                    }
                }
                f.write_str(") -> ")?;
                return func.ret_ty(db).substitute(&subst.args).fmt(db, f);
            }
            TyKind::BuiltinFunction(func) => {
                write!(f, "def {}(", func.name(db).as_str())?;
                for (i, param) in func.params(db).iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    match param {
                        BuiltinFunctionParam::Simple {
                            name,
                            type_ref,
                            default_value,
                            ..
                        } => {
                            f.write_str(name.as_str())?;
                            if !type_ref.is_unknown() {
                                f.write_str(": ")?;
                                type_ref.fmt(f)?;
                            }
                            if let Some(default_value) = default_value {
                                f.write_str(" = ")?;
                                f.write_str(default_value)?;
                            }
                        }
                        BuiltinFunctionParam::ArgsList { name, type_ref, .. } => {
                            f.write_char('*')?;
                            f.write_str(name.as_str())?;
                            if !type_ref.is_unknown() {
                                f.write_str(": ")?;
                                type_ref.fmt(f)?;
                            }
                        }
                        BuiltinFunctionParam::KwargsDict { name, type_ref, .. } => {
                            f.write_str("**")?;
                            f.write_str(name.as_str())?;
                            if !type_ref.is_unknown() {
                                f.write_str(": ")?;
                                type_ref.fmt(f)?;
                            }
                        }
                    }
                }
                f.write_str(") -> ")?;
                return func.ret_type_ref(db).fmt(f);
            }
            TyKind::BuiltinType(ty, _) => return f.write_str(ty.name(db).as_str()),
            TyKind::BoundVar(index) => return write!(f, "'{}", index),
            TyKind::Protocol(proto) => {
                let (name, ty) = match proto {
                    Protocol::Iterable(ty) => ("Iterable", ty),
                    Protocol::Sequence(ty) => ("Sequence", ty),
                    Protocol::Callable => return f.write_str("callable"),
                };
                return write!(f, "{}[{}]", name, ty.display(db).alt());
            }
            TyKind::Union(tys) => {
                return delimited(db, f, tys, " | ");
            }
            TyKind::Struct(_) => "struct",
            TyKind::Attribute(_) => "Attribute",
            TyKind::Rule(rule) => match rule.kind {
                RuleKind::Build => "rule",
                RuleKind::Repository => "repository_rule",
            },
            TyKind::Provider(provider) => {
                return write!(
                    f,
                    "Provider[{}]",
                    provider.name(db).map_or("_", Name::as_str)
                );
            }
            TyKind::ProviderInstance(provider) => provider.name(db).map_or("_", Name::as_str),
            TyKind::ProviderRawConstructor(_, _) => "ProviderRawConstructor",
            TyKind::TagClass(_) => "tag_class",
            TyKind::ModuleExtension(_) => "module_extension",
            TyKind::ModuleExtensionProxy(_) => "module_extension_proxy",
            TyKind::Tag(_) => "tag",
            TyKind::Target => "Target",
            TyKind::Macro(_) => "macro",
            TyKind::Aspect(_) => "Aspect",
            TyKind::Subrule(_) => "Subrule",
        };

        f.write_str(text)
    }

    fn fmt_alt(&self, db: &dyn Db, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TyKind::Function(_) => f.write_str("function"),
            TyKind::IntrinsicFunction(_, _) | TyKind::BuiltinFunction(_) => {
                f.write_str("builtin_function_or_method")
            }
            _ => self.fmt(db, f),
        }
    }
}
