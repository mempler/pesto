//! Callable signatures and parameter metadata. Parameter inference is lazy so
//! callers inspecting one argument need not evaluate the rest.

use std::iter;

use either::Either;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast::SyntaxNodePtr;

use super::Attribute;
use super::Provider;
use super::Rule;
use super::RuleKind;
use super::Tuple;
use super::Ty;
use super::TyKind;
use super::resolve_builtin_type_ref;
use super::resolve_builtin_type_ref_opt;
use super::with_tcx;
use crate::Db;
use crate::Name;
use crate::Param;
use crate::ParamInner;
use crate::def::ExprId;
use crate::def::Param as HirDefParam;
use crate::module;
use crate::source_map;
use crate::typeck::builtins::BuiltinFunctionParam;
use crate::typeck::builtins::common_attributes_query;
use crate::typeck::intrinsics::IntrinsicFunctionParam;

impl Ty {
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
                let mut common_attrs =
                    kind.common_attrs(db)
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
                                .iter()
                                .flat_map(|attrs| attrs.declared())
                                .map(|(name, attr)| rule_keyword(db, name, attr)),
                        )
                        .chain(common_attrs)
                        .chain(iter::once((
                            Param(RuleParam::Kwargs.into()),
                            TyKind::Dict(Self::string(), Self::any(), None).intern(),
                        ))),
                )
            }
            TyKind::Provider(provider) | TyKind::ProviderRawConstructor(_, provider) => {
                let types = match provider {
                    Provider::Builtin(builtin) => Either::Left(
                        builtin
                            .params(db)
                            .iter()
                            .map(|param| resolve_builtin_type_ref_opt(db, param.type_ref())),
                    ),
                    Provider::Custom(custom) => Either::Right(
                        custom
                            .fields
                            .iter()
                            .flat_map(|fields| &fields.fields)
                            .map(|_| Self::unknown()),
                    ),
                };
                Params::Provider(types.enumerate().map(|(index, ty)| {
                    let param = Param(ParamInner::ProviderParam {
                        provider: provider.clone(),
                        index,
                    });
                    (param, ty)
                }))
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
                    .attrs()
                    .map(|(name, attr)| rule_keyword(db, name, attr)),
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

fn rule_keyword(db: &dyn Db, name: &Name, attr: &Attribute) -> (Param, Ty) {
    let keyword = RuleParam::Keyword {
        name: name.clone(),
        attr: attr.clone(),
    };
    (Param(keyword.into()), attr.expected_ty(db))
}

enum Params<I1, I2, I3, I4, I5, I6, I7, I8> {
    Simple(I1),
    Intrinsic(I2),
    Builtin(I3),
    Rule(I4),
    Provider(I5),
    Tag(I6),
    Macro(I7),
    Subrule(I8),
}

impl<I1, I2, I3, I4, I5, I6, I7, I8> Iterator for Params<I1, I2, I3, I4, I5, I6, I7, I8>
where
    I1: Iterator<Item = (Param, Ty)>,
    I2: Iterator<Item = (Param, Ty)>,
    I3: Iterator<Item = (Param, Ty)>,
    I4: Iterator<Item = (Param, Ty)>,
    I5: Iterator<Item = (Param, Ty)>,
    I6: Iterator<Item = (Param, Ty)>,
    I7: Iterator<Item = (Param, Ty)>,
    I8: Iterator<Item = (Param, Ty)>,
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
