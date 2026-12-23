use std::collections::HashSet;
use std::sync::Arc;

use either::Either;
use pesto_bazel::BUILTINS_TYPES_DENY_LIST;
use pesto_bazel::BUILTINS_VALUES_DENY_LIST;
use pesto_bazel::Builtins;
use pesto_bazel::KNOWN_PROVIDER_TYPES;
use pesto_bazel::attr;
use pesto_bazel::builtin::Callable;
use pesto_bazel::builtin::Param;
use pesto_bazel::builtin::Type;
use pesto_bazel::builtin::Value;
use pesto_bazel::env;
use pesto_bazel::env::make_workspace_builtins;
use pesto_common::File;
use pesto_common::InFile;
use pesto_common::parse;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use rustc_hash::FxHashMap;
use smallvec::smallvec;

use crate::Db;
use crate::ExprId;
use crate::Name;
use crate::Ty;
use crate::TyContext;
use crate::TyKind;
use crate::TypeRef;
use crate::def::Argument;
use crate::def::Expr;
use crate::def::InternedString;
use crate::def::Literal;
use crate::def::resolver::Export;
use crate::def::resolver::Resolver;
use crate::source_map;
use crate::typeck::Aspect;
use crate::typeck::Attribute;
use crate::typeck::AttributeData;
use crate::typeck::AttributeKind;
use crate::typeck::CustomProvider;
use crate::typeck::CustomProviderFields;
use crate::typeck::DictLiteral;
use crate::typeck::Macro;
use crate::typeck::ModuleExtension;
use crate::typeck::Protocol;
use crate::typeck::Provider;
use crate::typeck::ProviderField;
use crate::typeck::Rule as TyRule;
use crate::typeck::RuleAttributes;
use crate::typeck::RuleKind;
use crate::typeck::Struct;
use crate::typeck::Subrule;
use crate::typeck::TagClass;
use crate::typeck::TagClassData;
use crate::typeck::Tuple;
use crate::typeck::rules::FileAccess;

const DEFAULT_DOC: &str = "See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.";

#[salsa::tracked]
pub(crate) struct BuiltinTypes {
    #[return_ref]
    pub(crate) types: FxHashMap<String, Ty>,
}

#[salsa::tracked]
pub(crate) struct BuiltinType {
    pub(crate) name: Name,
    #[return_ref]
    pub(crate) fields: Vec<BuiltinField>,
    #[return_ref]
    pub(crate) methods: Vec<BuiltinFunction>,
    #[return_ref]
    pub(crate) doc: String,
    pub(crate) indexable_by: Option<(TypeRef, TypeRef)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuiltinField {
    pub(crate) name: Name,
    pub(crate) type_ref: TypeRef,
    pub(crate) doc: String,
}

#[salsa::tracked]
pub(crate) struct BuiltinGlobals {
    #[return_ref]
    pub(crate) bzl_globals: APIGlobals,
    #[return_ref]
    pub(crate) bzlmod_globals: APIGlobals,
    #[return_ref]
    pub(crate) repo_globals: APIGlobals,
    #[return_ref]
    pub(crate) workspace_globals: APIGlobals,
    #[return_ref]
    pub(crate) cquery_globals: APIGlobals,
    #[return_ref]
    pub(crate) vendor_globals: APIGlobals,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct APIGlobals {
    pub(crate) functions: FxHashMap<String, BuiltinFunction>,
    pub(crate) variables: FxHashMap<String, TypeRef>,
}

impl APIGlobals {
    fn from_values<'a, I>(db: &dyn Db, providers: BuiltinProviders, values: I) -> Self
    where
        I: Iterator<Item = &'a Value>,
    {
        let mut functions = FxHashMap::default();
        let mut variables = FxHashMap::default();
        let providers = providers.providers(db);

        for value in values {
            // Skip deny-listed globals, which are handled directly by the
            // language server.
            if value.name.is_empty() || BUILTINS_VALUES_DENY_LIST.contains(&value.name.as_str()) {
                continue;
            }

            match (providers.get(value.name.as_str()), &value.callable) {
                (Some(provider), _) => {
                    variables.insert(value.name.clone(), TypeRef::Provider(*provider));
                }
                (None, Some(callable)) => {
                    functions.insert(
                        value.name.clone(),
                        builtin_function(db, &value.name, callable, &value.doc, None),
                    );
                }
                (None, None) => {
                    variables.insert(value.name.clone(), parse_type_ref(&value.r#type));
                }
            }
        }

        Self {
            functions,
            variables,
        }
    }
}

#[salsa::tracked]
pub(crate) struct BuiltinFunction {
    pub(crate) name: Name,
    #[return_ref]
    pub(crate) parent_type: Option<String>,
    #[return_ref]
    pub(crate) params: Vec<BuiltinFunctionParam>,
    #[return_ref]
    pub(crate) ret_type_ref: TypeRef,
    #[return_ref]
    pub(crate) doc: String,
}

fn select_type(db: &dyn Db, choices: &Ty) -> TyKind {
    let TyKind::Dict(_, value, literal) = choices.kind() else {
        return TyKind::Unknown;
    };
    if !value.is_unknown() {
        return value.kind().clone();
    }

    // A mixed dictionary may have no single common value type. A select
    // returns one branch, so preserve the union only if we can see all arms.
    let Some(lit) = literal else {
        return TyKind::Unknown;
    };
    let Some(expr) = lit.expr else {
        return TyKind::Unknown;
    };
    let Expr::Dict { entries } = &crate::module(db, expr.file)[expr.value] else {
        return TyKind::Unknown;
    };
    if entries.is_empty()
        || entries.len() != lit.known_keys.len()
        || lit
            .known_keys
            .iter()
            .any(|(_, ty)| ty.is_unknown() || ty.is_any())
    {
        return TyKind::Unknown;
    }
    Ty::union(lit.known_keys.iter().map(|(_, ty)| ty.widen()))
        .kind()
        .clone()
}

fn provider_fields(db: &dyn Db, file: File, expr: ExprId, ty: &Ty) -> Option<CustomProviderFields> {
    if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
        return Some(CustomProviderFields {
            expr: lit.expr,
            fields: lit
                .known_keys
                .iter()
                .filter_map(|(key, value)| {
                    let name = key.value(db);
                    (!name.is_empty()).then(|| ProviderField {
                        ty: None,
                        name: Name::from_str(name),
                        doc: match value.kind() {
                            TyKind::String(Some(s)) => {
                                Some(s.value(db).to_string().into_boxed_str())
                            }
                            _ => None,
                        },
                    })
                })
                .collect(),
        });
    }
    let module = crate::module(db, file);
    let Expr::List { exprs } = &module[expr] else {
        return None;
    };
    // Do not mistake a partially dynamic list for a closed field declaration.
    let fields = exprs
        .iter()
        .map(|expr| {
            let Expr::Literal {
                literal: Literal::String(name),
            } = module[*expr]
            else {
                return None;
            };
            Some(ProviderField {
                name: Name::from_str(name.value(db)),
                doc: None,
                ty: None,
            })
        })
        .collect::<Option<_>>()?;
    Some(CustomProviderFields { expr: None, fields })
}

impl BuiltinFunction {
    pub(crate) fn maybe_unique_ret_type<'a, I>(
        &'a self,
        tcx: &'a mut TyContext<'_>,
        file: File,
        call_expr: ExprId,
        mut args: I,
    ) -> Option<Ty>
    where
        I: Iterator<Item = (&'a Argument, &'a Ty)>,
    {
        let resolve_load_like =
            |tcx: &mut TyContext<'_>, args: &mut I, path_kw: &str, name_kw: &str| {
                let db = tcx.db;
                let mut path = None;
                let mut symbol_name = None;
                let mut pos_idx = 0usize;
                for (arg, ty) in args {
                    let str_val = match ty.kind() {
                        TyKind::String(Some(s)) => Some(s.value(db)),
                        _ => None,
                    };
                    match arg {
                        Argument::Simple { .. } => {
                            if pos_idx == 0 {
                                path = str_val;
                            } else if pos_idx == 1 {
                                symbol_name = str_val;
                            }
                            pos_idx += 1;
                        }
                        Argument::Keyword { name, .. } => {
                            if name.as_str() == path_kw {
                                path = str_val;
                            } else if name.as_str() == name_kw {
                                symbol_name = str_val;
                            }
                        }
                        _ => {}
                    }
                }

                let path = path?;
                let name = symbol_name?;
                let loaded_file = tcx.load_dependency(file, path).ok()??;

                Some(
                    match Resolver::resolve_export_in_file(db, loaded_file, &Name::from_str(name))?
                    {
                        Export::Variable(expr) => tcx.infer_expr(loaded_file, expr.expr),
                        Export::LoadItem(item) => tcx.infer_load_item(loaded_file, item.load_item),
                        Export::Function(_) => return None,
                    },
                )
            };

        let db = tcx.db;
        let ret_kind = match (
            self.parent_type(db).as_ref().map(String::as_str),
            self.name(db).as_str(),
        ) {
            (None, "depset") => {
                let mut elem_tys = Vec::new();
                let mut pos_idx = 0usize;
                for (arg, ty) in args {
                    let cur_pos = match arg {
                        Argument::Simple { .. } => {
                            let idx = pos_idx;
                            pos_idx += 1;
                            Some(idx)
                        }
                        _ => None,
                    };
                    let is_direct = cur_pos == Some(0)
                        || matches!(arg, Argument::Keyword { name, .. } if name.as_str() == "direct");
                    let is_transitive = cur_pos == Some(2)
                        || matches!(arg, Argument::Keyword { name, .. } if name.as_str() == "transitive");

                    if is_direct {
                        collect_iterable_elem_tys(ty, &mut elem_tys);
                    } else if is_transitive {
                        let mut outer_elems = Vec::new();
                        collect_iterable_elem_tys(ty, &mut outer_elems);
                        for outer in &outer_elems {
                            collect_depset_elem_tys(outer, &mut elem_tys);
                        }
                    }
                }
                TyKind::Depset(if elem_tys.is_empty() {
                    Ty::unknown()
                } else {
                    Ty::union(elem_tys.into_iter())
                })
            }
            (None, "select") => args
                .find(|(arg, _)| {
                    matches!(arg, Argument::Simple { .. })
                        || matches!(arg, Argument::Keyword { name, .. } if name.as_str() == "x")
                })
                .map_or(TyKind::Unknown, |(_, ty)| select_type(db, ty)),
            (None, "struct") => {
                let mut fields: Vec<(Name, Ty)> = Vec::new();
                let mut insert_or_replace = |name: Name, ty: Ty| {
                    if let Some((_, existing)) = fields.iter_mut().find(|(n, _)| *n == name) {
                        *existing = ty;
                    } else {
                        fields.push((name, ty));
                    }
                };
                for (arg, ty) in args {
                    match arg {
                        Argument::Keyword { name, .. } => {
                            insert_or_replace(name.clone(), ty.clone());
                        }
                        Argument::UnpackedDict { .. } => {
                            if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                                for (k, v) in &lit.known_keys {
                                    insert_or_replace(Name::from_str(k.value(db)), v.clone());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                TyKind::Struct(Some(Struct::Inline {
                    call_expr: InFile {
                        file,
                        value: call_expr,
                    },
                    fields: fields.into_boxed_slice(),
                }))
            }
            (None, "provider") => {
                let mut fields = None;
                let mut doc = None;
                let mut has_init = false;
                for (arg, ty) in args {
                    if let Argument::Keyword { name, expr } = arg {
                        match name.as_str() {
                            "doc" => {
                                if let TyKind::String(Some(s)) = ty.kind() {
                                    doc = Some(*s);
                                }
                            }
                            "fields" => fields = provider_fields(db, file, *expr, ty),
                            "init" => {
                                has_init = true;
                            }
                            _ => {}
                        }
                    }
                }

                let lhs = source_map(db, file)
                    .expr_map_back
                    .get(&call_expr)
                    .and_then(|ptr| ptr.try_to_node(&parse(db, file).syntax(db)))
                    .and_then(|expr| expr.syntax().parent())
                    .and_then(ast::AssignStmt::cast)
                    .and_then(|assign_stmt| assign_stmt.lhs());

                let extract_name = |expr: ast::Expression| {
                    match expr {
                        ast::Expression::Name(name_ref) => Some(name_ref),
                        _ => None,
                    }
                    .and_then(|name_ref| name_ref.name())
                    .as_ref()
                    .and_then(|name| {
                        let text = name.text();
                        if text.is_empty() {
                            None
                        } else {
                            Some(Name::from_str(text))
                        }
                    })
                };

                if has_init {
                    let (provider_name, ctor_name) = lhs
                        .and_then(|lhs| match lhs {
                            ast::Expression::Tuple(tuple_expr) => {
                                let mut elements = tuple_expr.elements();
                                let provider_name = elements.next().and_then(extract_name);
                                let ctor_name = elements.next().and_then(extract_name);
                                Some((provider_name, ctor_name))
                            }
                            _ => None,
                        })
                        .unwrap_or_default();

                    let provider = Provider::Custom(Arc::new(CustomProvider {
                        origin: InFile {
                            file,
                            value: call_expr,
                        },
                        has_init,
                        name: provider_name,
                        doc,
                        fields,
                    }));

                    TyKind::Tuple(Tuple::Simple(smallvec![
                        TyKind::Provider(provider.clone()).intern(),
                        TyKind::ProviderRawConstructor(
                            ctor_name.unwrap_or_else(|| Name::new_inline("ctor")),
                            provider
                        )
                        .intern(),
                    ]))
                } else {
                    let name = lhs
                        .and_then(|lhs| match lhs {
                            ast::Expression::Name(name_ref) => Some(name_ref),
                            _ => None,
                        })
                        .and_then(|name_ref| name_ref.name())
                        .as_ref()
                        .map(|name| Name::from_str(name.text()));
                    TyKind::Provider(Provider::Custom(Arc::new(CustomProvider {
                        origin: InFile {
                            file,
                            value: call_expr,
                        },
                        has_init,
                        name,
                        doc,
                        fields,
                    })))
                }
            }

            (None, rule_fn_name @ ("rule" | "repository_rule")) => {
                let mut attrs: Option<RuleAttributes> = None;
                let mut parent_attrs: Option<Arc<RuleAttributes>> = None;
                let mut doc = None;
                for (arg, ty) in args {
                    if let Argument::Keyword { name, .. } = arg {
                        match name.as_str() {
                            "doc" => {
                                if let TyKind::String(Some(s)) = ty.kind() {
                                    doc = Some(*s);
                                }
                            }
                            "attrs" => {
                                if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                                    attrs = Some(attrs_from_dict_literal(db, lit, false));
                                }
                            }
                            "parent" if rule_fn_name == "rule" => {
                                if let TyKind::Rule(parent_rule) = ty.kind() {
                                    parent_attrs.clone_from(&parent_rule.attrs);
                                }
                            }
                            _ => {}
                        }
                    }
                }

                let merged_attrs = match (parent_attrs, attrs) {
                    (Some(parent), Some(child)) => {
                        Some(merge_rule_attributes(&parent.attrs, child))
                    }
                    (Some(parent), None) => Some((*parent).clone()),
                    (None, Some(child)) => Some(child),
                    (None, None) => None,
                };

                TyKind::Rule(TyRule {
                    kind: if rule_fn_name == "rule" {
                        RuleKind::Build
                    } else {
                        RuleKind::Repository
                    },
                    doc: doc.map(|doc| doc.value(db).clone()),
                    attrs: merged_attrs.map(Arc::new),
                })
            }

            (None, "aspect") => {
                let mut attrs = None;
                let mut doc = None;
                for (arg, ty) in args {
                    if let Argument::Keyword { name, .. } = arg {
                        match name.as_str() {
                            "doc" => {
                                if let TyKind::String(Some(s)) = ty.kind() {
                                    doc = Some(*s);
                                }
                            }
                            "attrs" => {
                                if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                                    attrs = Some(Arc::new(attrs_from_dict_literal(db, lit, false)));
                                }
                            }
                            _ => {}
                        }
                    }
                }

                TyKind::Aspect(Arc::new(Aspect { attrs, doc }))
            }

            (None, "subrule") => {
                let mut implementation = None;
                let mut attrs = None;
                let mut doc = None;
                for (arg, ty) in args {
                    if let Argument::Keyword { name, .. } = arg {
                        match name.as_str() {
                            "implementation" => {
                                if let TyKind::Function(def) = ty.kind() {
                                    implementation = Some(def.clone());
                                }
                            }
                            "doc" => {
                                if let TyKind::String(Some(s)) = ty.kind() {
                                    doc = Some(*s);
                                }
                            }
                            "attrs" => {
                                if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                                    attrs = Some(Arc::new(attrs_from_dict_literal(db, lit, false)));
                                }
                            }
                            _ => {}
                        }
                    }
                }

                TyKind::Subrule(Arc::new(Subrule {
                    implementation,
                    attrs,
                    doc,
                }))
            }

            (Some("attr"), attr) => {
                let mut doc: Option<InternedString> = None;
                let mut mandatory = false;
                let mut files = FileAccess::default();
                let mut default_ptr = None;
                for (arg, ty) in args {
                    if let Argument::Keyword { name, expr } = arg {
                        match name.as_str() {
                            "doc" => {
                                if let TyKind::String(Some(s)) = ty.kind() {
                                    doc = Some(*s);
                                }
                            }
                            "executable" => {
                                files.executable = matches!(ty.kind(), TyKind::Bool(Some(true)));
                            }
                            "allow_single_file" => {
                                files.single_file =
                                    matches!(ty.kind(), TyKind::Bool(Some(true)) | TyKind::List(_));
                            }
                            "mandatory" => {
                                if let TyKind::Bool(Some(b)) = ty.kind() {
                                    mandatory = *b;
                                }
                            }
                            "default" => {
                                files.has_default = !matches!(ty.kind(), TyKind::None);
                                if let Some(ptr) = source_map(db, file).expr_map_back.get(expr) {
                                    default_ptr = Some(ptr.syntax_node_ptr());
                                }
                            }
                            _ => {}
                        }
                    }
                }

                let source = source_map(db, file)
                    .expr_map_back
                    .get(&call_expr)
                    .map(|ptr| InFile {
                        file,
                        value: ptr.syntax_node_ptr(),
                    });

                let mut attribute = Attribute::new(
                    match attr {
                        "bool" => AttributeKind::Bool,
                        "int" => AttributeKind::Int,
                        "int_list" => AttributeKind::IntList,
                        "label" => AttributeKind::Label,
                        "label_keyed_string_dict" => AttributeKind::LabelKeyedStringDict,
                        "label_list" => AttributeKind::LabelList,
                        "label_list_dict" => AttributeKind::LabelListDict,
                        "dormant_label" => AttributeKind::DormantLabel,
                        "dormant_label_list" => AttributeKind::DormantLabelList,
                        "output" => AttributeKind::Output,
                        "output_list" => AttributeKind::OutputList,
                        "string" => AttributeKind::String,
                        "string_keyed_label_dict" => AttributeKind::StringKeyedLabelDict,
                        "string_dict" => AttributeKind::StringDict,
                        "string_list" => AttributeKind::StringList,
                        "string_list_dict" => AttributeKind::StringListDict,
                        _ => return None,
                    },
                    doc,
                    mandatory,
                    default_ptr.map(|text_range| {
                        Either::Left(InFile {
                            file,
                            value: text_range,
                        })
                    }),
                    source,
                );
                attribute.files = files;
                TyKind::Attribute(Some(attribute))
            }

            (None, "tag_class") => {
                let mut attrs = None;
                let mut attrs_expr = None;
                let mut doc = None;
                let mut pos_idx = 0usize;
                for (arg, ty) in args {
                    let is_attrs = match arg {
                        Argument::Simple { .. } => {
                            let hit = pos_idx == 0;
                            pos_idx += 1;
                            hit
                        }
                        Argument::Keyword { name, .. } => name.as_str() == "attrs",
                        _ => false,
                    };
                    if is_attrs {
                        if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                            attrs_expr = lit.expr;
                            attrs = Some(
                                lit.known_keys
                                    .iter()
                                    .filter_map(|(name, ty)| match ty.kind() {
                                        TyKind::Attribute(Some(attr)) => Some(AttributeData {
                                            name: Name::from_str(name.value(db)),
                                            attr: attr.clone(),
                                        }),
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .into_boxed_slice(),
                            );
                        }
                    } else if let Argument::Keyword { name, .. } = arg
                        && name.as_str() == "doc"
                        && let TyKind::String(Some(s)) = ty.kind()
                    {
                        doc = Some(*s);
                    }
                }

                TyKind::TagClass(Arc::new(TagClass {
                    attrs,
                    doc,
                    attrs_expr,
                }))
            }

            (None, "module_extension") => {
                let mut doc = None;
                let mut tag_classes = None;
                let mut tag_classes_expr = None;
                let mut pos_idx = 0usize;
                for (arg, ty) in args {
                    let is_tag_classes = match arg {
                        Argument::Simple { .. } => {
                            let hit = pos_idx == 1;
                            pos_idx += 1;
                            hit
                        }
                        Argument::Keyword { name, .. } => name.as_str() == "tag_classes",
                        _ => false,
                    };
                    if is_tag_classes {
                        let TyKind::Dict(_, _, Some(lit)) = ty.kind() else {
                            continue;
                        };
                        tag_classes_expr = lit.expr;
                        tag_classes = Some(
                            lit.known_keys
                                .iter()
                                .filter_map(|(name, ty)| match ty.kind() {
                                    TyKind::TagClass(tag_class) => Some(TagClassData {
                                        name: Name::from_str(name.value(db)),
                                        tag_class: Arc::clone(tag_class),
                                    }),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .into_boxed_slice(),
                        );
                    } else if let Argument::Keyword { name, .. } = arg
                        && name.as_str() == "doc"
                        && let TyKind::String(Some(s)) = ty.kind()
                    {
                        doc = Some(s.value(db).clone());
                    }
                }

                TyKind::ModuleExtension(Arc::new(ModuleExtension {
                    doc,
                    tag_classes,
                    tag_classes_expr,
                }))
            }

            (None, "macro") => {
                let mut explicit_attrs: Option<RuleAttributes> = None;
                let mut inherited_attrs: Vec<(Name, Option<Attribute>)> = Vec::new();
                let mut inherited_disallowed: Vec<Name> = Vec::new();
                let mut doc = None;
                for (arg, ty) in args {
                    if let Argument::Keyword { name, .. } = arg {
                        match name.as_str() {
                            "doc" => {
                                if let TyKind::String(Some(s)) = ty.kind() {
                                    doc = Some(*s);
                                }
                            }
                            "attrs" => {
                                if let TyKind::Dict(_, _, Some(lit)) = ty.kind() {
                                    explicit_attrs = Some(attrs_from_dict_literal(db, lit, true));
                                }
                            }
                            "inherit_attrs" => match ty.kind() {
                                TyKind::String(Some(s)) if s.value(db).as_ref() == "common" => {
                                    let common = common_attributes_query(db);
                                    for (name, attr) in common.build(db) {
                                        inherited_attrs.push((name.clone(), Some(attr.clone())));
                                    }
                                }
                                TyKind::Rule(rule) => {
                                    let common = common_attributes_query(db);
                                    for (name, attr) in common.build(db) {
                                        inherited_attrs.push((name.clone(), Some(attr.clone())));
                                    }
                                    if let Some(rule_attrs) = &rule.attrs {
                                        inherited_attrs.extend(rule_attrs.attrs.iter().cloned());
                                    }
                                }
                                TyKind::Macro(parent_macro) => {
                                    if let Some(parent_attrs) = &parent_macro.attrs {
                                        inherited_attrs.extend(parent_attrs.attrs.iter().cloned());
                                    }
                                    inherited_disallowed
                                        .extend(parent_macro.disallowed.iter().cloned());
                                }
                                TyKind::BuiltinFunction(func) => {
                                    for param in func.params(db) {
                                        if let BuiltinFunctionParam::Simple {
                                            name,
                                            type_ref,
                                            doc,
                                            is_mandatory,
                                            ..
                                        } = param
                                        {
                                            let kind = attr_kind_from_type_ref(type_ref);
                                            inherited_attrs.push((
                                                name.clone(),
                                                Some(Attribute::new(
                                                    kind,
                                                    Some(InternedString::new(
                                                        db,
                                                        doc.clone().into_boxed_str(),
                                                    )),
                                                    *is_mandatory,
                                                    None,
                                                    None,
                                                )),
                                            ));
                                        }
                                    }
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                }

                // Implicit attributes present on every Bazel 8/9 symbolic macro.
                let mut base_attrs = vec![
                    (
                        Name::new_inline("name"),
                        Some(Attribute::new(
                            AttributeKind::String,
                            Some(InternedString::new(
                                db,
                                "A unique name for this macro instance.".into(),
                            )),
                            true,
                            None,
                            None,
                        )),
                    ),
                    (
                        Name::new_inline("visibility"),
                        Some(Attribute::new(
                            AttributeKind::LabelList,
                            Some(InternedString::new(
                                db,
                                "Controls visibility of targets declared by this macro.".into(),
                            )),
                            false,
                            None,
                            None,
                        )),
                    ),
                ];

                // Merge inherited attrs onto implicit base attrs (without duplicating `name`/`visibility`).
                for (name, attr) in inherited_attrs {
                    if let Some(existing) = base_attrs.iter_mut().find(|(n, _)| *n == name) {
                        existing.1 = attr;
                    } else {
                        base_attrs.push((name, attr));
                    }
                }

                let explicit_expr = explicit_attrs.as_ref().and_then(|a| a.expr);
                let mut disallowed: Vec<Name> = inherited_disallowed;
                let merged = if let Some(explicit) = explicit_attrs {
                    // Any attr re-declared in the child is no longer disallowed.
                    disallowed.retain(|d| !explicit.attrs.iter().any(|(n, _)| n == d));
                    let mut out = merge_rule_attributes(&base_attrs, explicit);
                    out.expr = explicit_expr;
                    out
                } else {
                    RuleAttributes {
                        attrs: base_attrs,
                        expr: None,
                    }
                };

                TyKind::Macro(Macro {
                    attrs: Some(Arc::new(merged)),
                    doc,
                    disallowed: disallowed.into_boxed_slice(),
                })
            }

            (None, "use_extension") => {
                let ty = resolve_load_like(tcx, &mut args, "extension_bzl_file", "extension_name")?;
                let TyKind::ModuleExtension(module_extension) = ty.kind() else {
                    return None;
                };
                let module_extension = Arc::clone(module_extension);
                TyKind::ModuleExtensionProxy(module_extension)
            }

            (None, "use_repo_rule") => {
                let ty = resolve_load_like(tcx, &mut args, "repo_rule_bzl_file", "repo_rule_name")?;
                return match ty.kind() {
                    TyKind::Rule(TyRule {
                        kind: RuleKind::Repository,
                        ..
                    }) => Some(ty),
                    _ => None,
                };
            }

            _ => return None,
        };

        Some(ret_kind.intern())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BuiltinFunctionParam {
    Simple {
        name: Name,
        type_ref: TypeRef,
        doc: String,
        default_value: Option<String>,
        positional: bool,
        is_mandatory: bool,
    },
    ArgsList {
        name: Name,
        type_ref: TypeRef,
        doc: String,
    },
    KwargsDict {
        name: Name,
        type_ref: TypeRef,
        doc: String,
    },
}

impl BuiltinFunctionParam {
    #[expect(clippy::unnecessary_wraps)]
    pub(crate) fn type_ref(&self) -> Option<TypeRef> {
        Some(match self {
            Self::Simple { type_ref, .. }
            | Self::ArgsList { type_ref, .. }
            | Self::KwargsDict { type_ref, .. } => type_ref.clone(),
        })
    }

    pub(crate) fn is_mandatory(&self) -> bool {
        match self {
            Self::Simple { is_mandatory, .. } => *is_mandatory,
            _ => false,
        }
    }

    pub(crate) fn name(&self) -> Name {
        match self {
            Self::Simple { name, .. }
            | Self::ArgsList { name, .. }
            | Self::KwargsDict { name, .. } => name.clone(),
        }
    }

    pub(crate) fn doc(&self) -> &str {
        match self {
            Self::Simple { doc, .. }
            | Self::ArgsList { doc, .. }
            | Self::KwargsDict { doc, .. } => doc,
        }
    }
}

#[salsa::tracked]
pub(crate) struct BuiltinProvider {
    #[return_ref]
    pub(crate) name: Name,
    #[return_ref]
    pub(crate) params: Vec<BuiltinFunctionParam>,
    #[return_ref]
    pub(crate) fields: Vec<BuiltinField>,
    #[return_ref]
    pub(crate) doc: String,
}

#[salsa::tracked]
pub(crate) struct BuiltinProviders {
    #[return_ref]
    pub(crate) providers: FxHashMap<String, BuiltinProvider>,
}

#[salsa::input]
pub struct BuiltinDefs {
    #[return_ref]
    pub builtins: Builtins,
    #[return_ref]
    pub rules: Builtins,
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
pub(crate) fn builtin_providers_query(db: &dyn Db, defs: BuiltinDefs) -> BuiltinProviders {
    // Collect all known provider types.
    let builtins = defs.builtins(db);
    let mut providers = FxHashMap::default();
    let known_provider_tys: FxHashMap<String, &Type> = builtins
        .r#type
        .iter()
        .filter(|ty| KNOWN_PROVIDER_TYPES.contains(&ty.name.as_str()))
        .map(|ty| (ty.name.clone(), ty))
        .collect();

    for value in builtins
        .global
        .iter()
        .chain(builtins.r#type.iter().flat_map(|ty| ty.field.iter()))
    {
        if let Some(ty) = known_provider_tys.get(value.name.as_str()) {
            providers.insert(
                ty.name.clone(),
                builtin_provider(db, ty, value.callable.as_ref()),
            );
        }
    }

    for (name, ty) in &known_provider_tys {
        if !providers.contains_key(name.as_str()) {
            providers.insert(ty.name.clone(), builtin_provider(db, ty, None));
        }
    }

    BuiltinProviders::new(db, providers)
}

pub(crate) fn builtin_globals(db: &dyn Db) -> BuiltinGlobals {
    let defs = db.get_builtin_defs();
    builtin_globals_query(db, defs)
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
pub(crate) fn builtin_globals_query(db: &dyn Db, defs: BuiltinDefs) -> BuiltinGlobals {
    let builtins = defs.builtins(db);
    let rules = defs.rules(db);
    let providers = builtin_providers_query(db, defs);

    let bzl_globals = APIGlobals::from_values(
        db,
        providers,
        env::make_bzl_builtins()
            .global
            .iter()
            .chain(env::make_build_builtins().global.iter())
            .chain(builtins.global.iter())
            .chain(rules.global.iter()),
    );
    let bzlmod_globals = APIGlobals::from_values(
        db,
        providers,
        env::make_module_bazel_builtins().global.iter(),
    );
    let repo_globals =
        APIGlobals::from_values(db, providers, env::make_repo_builtins().global.iter());
    let workspace_globals =
        APIGlobals::from_values(db, providers, make_workspace_builtins().global.iter());
    let cquery_globals =
        APIGlobals::from_values(db, providers, env::make_cquery_builtins().global.iter());
    let vendor_globals =
        APIGlobals::from_values(db, providers, env::make_vendor_builtins().global.iter());

    BuiltinGlobals::new(
        db,
        bzl_globals,
        bzlmod_globals,
        repo_globals,
        workspace_globals,
        cquery_globals,
        vendor_globals,
    )
}

pub(crate) fn builtin_types(db: &dyn Db) -> BuiltinTypes {
    let defs = db.get_builtin_defs();
    builtin_types_query(db, defs)
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
pub(crate) fn builtin_types_query(db: &dyn Db, defs: BuiltinDefs) -> BuiltinTypes {
    let mut types = FxHashMap::default();
    let builtins = defs.builtins(db);
    let rules = defs.rules(db);
    let mut missing_module_members = env::make_missing_module_members();
    let providers = builtin_providers_query(db, defs).providers(db);

    // Add all builtin providers.
    types.extend(providers.iter().map(|(name, provider)| {
        (
            name.clone(),
            TyKind::ProviderInstance(Provider::Builtin(*provider)).intern(),
        )
    }));

    for type_ in &builtins.r#type {
        // Skip deny-listed types, which are handled directly by `intrinsics.rs`, and provider types,
        // which are handled above.
        if type_.name.is_empty()
            || BUILTINS_TYPES_DENY_LIST.contains(&type_.name.as_str())
            || KNOWN_PROVIDER_TYPES.contains(&type_.name.as_str())
        {
            continue;
        }

        // Collect fields and methods.
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        let mut seen_fields = HashSet::new();
        let mut seen_methods = HashSet::new();
        let workspace_builtins = make_workspace_builtins();

        // Special handling for the "native" type, which includes all native rules.
        if type_.name == "native" {
            // We also add symbols that are normally only available from `WORKSPACE` files, like
            // `register_execution_platforms` and `register_toolchains`. This is technically
            // incorrect if bzlmod is enabled, so we should revisit this approach in the future.
            for rule in rules.global.iter().chain(
                workspace_builtins
                    .global
                    .iter()
                    .filter(|global| !["workspace"].contains(&global.name.as_str())),
            ) {
                if let Some(callable) = &rule.callable {
                    if seen_methods.contains(&rule.name.as_str()) {
                        continue;
                    }

                    seen_methods.insert(rule.name.as_str());
                    methods.push(builtin_function(
                        db,
                        &rule.name,
                        callable,
                        &rule.doc,
                        Some(&type_.name),
                    ));
                }
            }
        }

        let missing_fields = missing_module_members
            .remove(&type_.name)
            .unwrap_or_default();

        for field in type_.field.iter().chain(missing_fields.iter()) {
            if let Some(callable) = &field.callable {
                // Filter out duplicates.
                if seen_methods.insert(field.name.as_str()) {
                    match providers.get(field.name.as_str()) {
                        Some(provider) => {
                            fields.push(BuiltinField {
                                name: provider.name(db).clone(),
                                type_ref: TypeRef::Provider(*provider),
                                doc: normalize_doc_text(&field.doc),
                            });
                        }
                        None => {
                            methods.push(builtin_function(
                                db,
                                &field.name,
                                callable,
                                &field.doc,
                                Some(&type_.name),
                            ));
                        }
                    }
                }
            } else if seen_fields.insert(field.name.as_str()) {
                let type_ref = match providers.get(field.name.as_str()) {
                    Some(provider) => TypeRef::Provider(*provider),
                    None => maybe_field_type_ref_override(&type_.name, &field.name)
                        .unwrap_or_else(|| parse_type_ref(&field.r#type)),
                };

                fields.push(BuiltinField {
                    name: Name::from_str(&field.name),
                    type_ref,
                    doc: normalize_doc_text(&field.doc),
                });
            }
        }

        let indexable_by = match type_.name.as_str() {
            "ToolchainContext" => Some((
                TypeRef::Union(vec![
                    TypeRef::Name(Name::new_inline("string"), None),
                    TypeRef::Name(Name::new_inline("Label"), None),
                ]),
                TypeRef::Union(vec![
                    TypeRef::Name(Name::new_inline("ToolchainInfo"), None),
                    TypeRef::Name(Name::new_inline("None"), None),
                ]),
            )),
            "ExecGroupCollection" => Some((
                TypeRef::Name(Name::new_inline("string"), None),
                TypeRef::Name(Name::new_inline("ExecGroupContext"), None),
            )),
            _ => None,
        };

        types.insert(
            type_.name.clone(),
            TyKind::BuiltinType(
                BuiltinType::new(
                    db,
                    Name::from_str(&type_.name),
                    fields,
                    methods,
                    normalize_doc_text(&type_.doc),
                    indexable_by,
                ),
                None,
            )
            .intern(),
        );
    }

    BuiltinTypes::new(db, types)
}

fn builtin_function(
    db: &dyn Db,
    name: &str,
    callable: &Callable,
    doc: &str,
    parent_name: Option<&str>,
) -> BuiltinFunction {
    // The exported signatures omit or misreport these constructor results.
    let ret_type_ref = match name {
        "Label" => "Label",
        "transition" if parent_name.is_none() => "transition",
        _ => callable.return_type.as_str(),
    };

    BuiltinFunction::new(
        db,
        Name::from_str(name),
        parent_name.map(ToString::to_string),
        callable.param.iter().map(builtin_param).collect(),
        parse_type_ref(ret_type_ref),
        if doc.is_empty() {
            DEFAULT_DOC.to_string()
        } else {
            normalize_doc_text(doc)
        },
    )
}

fn builtin_param(param: &Param) -> BuiltinFunctionParam {
    let name = Name::from_str(param.name.trim_start_matches('*'));
    if param.is_star_arg {
        BuiltinFunctionParam::ArgsList {
            name,
            type_ref: maybe_strip_iterable_or_dict(parse_type_ref(&param.r#type)),
            doc: normalize_doc_text(&param.doc),
        }
    } else if param.is_star_star_arg {
        BuiltinFunctionParam::KwargsDict {
            name,
            type_ref: maybe_strip_iterable_or_dict(parse_type_ref(&param.r#type)),
            doc: normalize_doc_text(&param.doc),
        }
    } else {
        BuiltinFunctionParam::Simple {
            name,
            type_ref: parse_type_ref(&param.r#type),
            doc: normalize_doc_text(&param.doc),
            default_value: if param.default_value.is_empty() {
                None
            } else {
                Some(param.default_value.clone())
            },
            positional: true,
            is_mandatory: param.is_mandatory,
        }
    }
}

fn builtin_provider(db: &dyn Db, ty: &Type, callable: Option<&Callable>) -> BuiltinProvider {
    let params = match callable {
        Some(callable) => callable.param.iter().map(builtin_param).collect(),
        None if matches!(ty.name.as_str(), "ToolchainInfo" | "OutputGroupInfo") => {
            vec![BuiltinFunctionParam::KwargsDict {
                name: Name::new_inline("kwargs"),
                type_ref: TypeRef::Unknown,
                doc: String::new(),
            }]
        }
        None => ty
            .field
            .iter()
            .filter(|field| field.callable.is_none())
            .map(|field| BuiltinFunctionParam::Simple {
                name: Name::from_str(&field.name),
                type_ref: parse_type_ref(&field.r#type),
                doc: normalize_doc_text(&field.doc),
                default_value: None,
                positional: false,
                is_mandatory: false,
            })
            .collect(),
    };

    let provider_fields = ty
        .field
        .iter()
        .map(|field| BuiltinField {
            name: Name::from_str(&field.name),
            type_ref: maybe_field_type_ref_override(&ty.name, &field.name)
                .unwrap_or_else(|| parse_type_ref(&field.r#type)),
            doc: normalize_doc_text(&field.doc),
        })
        .collect();
    BuiltinProvider::new(
        db,
        Name::from_str(&ty.name),
        params,
        provider_fields,
        normalize_doc_text(&ty.doc),
    )
}

#[salsa::tracked]
pub(crate) struct CommonAttributes {
    #[return_ref]
    pub(crate) build: Vec<(Name, Attribute)>,
    #[return_ref]
    pub(crate) repository: Vec<(Name, Attribute)>,
}

impl CommonAttributes {
    pub(crate) fn get<'a>(
        &'a self,
        db: &'a dyn Db,
        kind: RuleKind,
        index: usize,
    ) -> (&'a Name, &'a Attribute) {
        let (name, attr) = &match kind {
            RuleKind::Build => self.build(db),
            RuleKind::Repository => self.repository(db),
        }[index];
        (name, attr)
    }
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
pub(crate) fn common_attributes_query(db: &dyn Db) -> CommonAttributes {
    let map_attrs = |attrs: Vec<attr::Attribute>| {
        attrs
            .into_iter()
            .map(|attr| {
                use AttributeKind::*;

                (
                    Name::from_str(&attr.name),
                    Attribute {
                        kind: match attr.r#type {
                            attr::AttributeKind::Bool => Bool,
                            attr::AttributeKind::Int => Int,
                            attr::AttributeKind::IntList => IntList,
                            attr::AttributeKind::Label => Label,
                            attr::AttributeKind::LabelKeyedStringDict => LabelKeyedStringDict,
                            attr::AttributeKind::LabelList => LabelList,
                            attr::AttributeKind::LabelListDict => LabelListDict,
                            attr::AttributeKind::DormantLabel => DormantLabel,
                            attr::AttributeKind::DormantLabelList => DormantLabelList,
                            attr::AttributeKind::Output => Output,
                            attr::AttributeKind::OutputList => OutputList,
                            attr::AttributeKind::String => String,
                            attr::AttributeKind::StringDict => StringDict,
                            attr::AttributeKind::StringList => StringList,
                            attr::AttributeKind::StringListDict => StringListDict,
                            attr::AttributeKind::StringKeyedLabelDict => StringKeyedLabelDict,
                        },
                        doc: Some(InternedString::new(
                            db,
                            normalize_doc_text(&attr.doc).into_boxed_str(),
                        )),
                        mandatory: attr.is_mandatory,
                        files: FileAccess::default(),
                        default_value: Some(Either::Right(InternedString::new(
                            db,
                            attr.default_value.into_boxed_str(),
                        ))),
                        source: None,
                    },
                )
            })
            .collect()
    };

    let common = attr::make_common_attributes();
    CommonAttributes::new(db, map_attrs(common.build), map_attrs(common.repository))
}

/// Normalizes text from the generated Bazel documentation.
fn normalize_doc_text(text: &str) -> String {
    normalize_doc(text, false)
}

fn normalize_doc(text: &str, is_type: bool) -> String {
    if !is_type {
        return html_to_markdown(text);
    }

    // For type parsing, strip HTML tags and decode entities to plain text.
    let mut s = String::new();
    let mut in_tag = false;
    let mut tag = String::new();

    for ch in text.chars() {
        match (ch, in_tag) {
            ('<', _) => in_tag = true,
            ('>', _) => {
                if tag == "p" {
                    s.push_str("\n\n");
                }
                in_tag = false;
                tag.clear();
            }
            (_, true) => tag.push(ch),
            (_, false) => s.push(ch),
        }
    }

    decode_html_entities(&s)
}

fn is_known_html_tag(tag_name: &str) -> bool {
    matches!(
        tag_name,
        "a" | "b"
            | "strong"
            | "i"
            | "em"
            | "var"
            | "code"
            | "tt"
            | "pre"
            | "p"
            | "br"
            | "ul"
            | "ol"
            | "li"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "table"
            | "thead"
            | "tbody"
            | "tr"
            | "th"
            | "td"
            | "dl"
            | "dt"
            | "dd"
            | "div"
            | "span"
            | "hr"
    )
}

fn extract_href_attr(attrs: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let idx = lower.find("href=")?;
    let rest = &attrs[idx + 5..];
    let (quote, after_quote) = if let Some(r) = rest.strip_prefix('"') {
        ('"', r)
    } else if let Some(r) = rest.strip_prefix('\'') {
        ('\'', r)
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        return Some(rest[..end].to_string());
    };
    let end = after_quote.find(quote)?;
    Some(after_quote[..end].to_string())
}

fn resolve_bazel_doc_href(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') {
        return None;
    }
    if href.starts_with("https://") || href.starts_with("http://") {
        return Some(href.to_string());
    }
    if let Some(rest) = href.strip_prefix("../") {
        let (path, frag) = match rest.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (rest, None),
        };
        let path = path.strip_suffix(".html").unwrap_or(path);
        return Some(match frag {
            Some(f) => format!("https://bazel.build/rules/lib/{path}#{f}"),
            None => format!("https://bazel.build/rules/lib/{path}"),
        });
    }
    if href.starts_with("/docs/") {
        return Some(format!("https://bazel.build{href}"));
    }
    if !href.contains('/') {
        let (path, frag) = match href.split_once('#') {
            Some((p, f)) => (p, Some(f)),
            None => (href, None),
        };
        if let Some(stem) = path.strip_suffix(".html") {
            return Some(match frag {
                Some(f) => format!("https://bazel.build/rules/lib/builtins/{stem}#{f}"),
                None => format!("https://bazel.build/rules/lib/builtins/{stem}"),
            });
        }
    }
    None
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';')
            && semi <= 10
        {
            let entity = &after_amp[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                _ => {
                    if let Some(hex) = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else if let Some(dec) = entity.strip_prefix('#') {
                        dec.parse::<u32>().ok().and_then(char::from_u32)
                    } else {
                        None
                    }
                }
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut newlines = 0usize;
    for ch in input.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn flush_table(rows: &mut Vec<(bool, Vec<String>)>, out: &mut String) {
    if rows.is_empty() {
        return;
    }
    let col_count = rows.iter().map(|(_, cells)| cells.len()).max().unwrap_or(0);
    if col_count == 0 {
        rows.clear();
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    for (idx, (_, cells)) in rows.iter().enumerate() {
        out.push('|');
        for col in 0..col_count {
            let cell = cells
                .get(col)
                .map_or_default(|c| c.replace('\n', " ").trim().to_string());
            out.push(' ');
            out.push_str(&cell);
            out.push_str(" |");
        }
        out.push('\n');
        if idx == 0 {
            out.push('|');
            for _ in 0..col_count {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    out.push('\n');
    rows.clear();
}

fn html_to_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_pre = false;
    let mut in_code = false;
    let mut link_stack: Vec<Option<String>> = Vec::new();
    let mut in_table = false;
    let mut table_rows: Vec<(bool, Vec<String>)> = Vec::new();
    let mut current_row_is_header = false;
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell: Option<String> = None;

    let mut i = 0usize;
    let bytes = text.as_bytes();

    let push_text = |chunk: &str,
                     out: &mut String,
                     current_cell: &mut Option<String>,
                     decode_entities: bool| {
        let decoded = if decode_entities {
            decode_html_entities(chunk)
        } else {
            chunk.to_string()
        };
        if let Some(cell) = current_cell.as_mut() {
            cell.push_str(&decoded);
        } else {
            out.push_str(&decoded);
        }
    };

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel_end) = text[i..].find('>') {
                let raw_tag = &text[i + 1..i + rel_end];
                let trimmed = raw_tag.trim();
                let is_closing = trimmed.starts_with('/');
                let body = trimmed
                    .strip_prefix('/')
                    .unwrap_or(trimmed)
                    .trim_end_matches('/')
                    .trim();
                let (tag_name_raw, attrs) = match body.find(|c: char| c.is_whitespace()) {
                    Some(pos) => (&body[..pos], body[pos..].trim()),
                    None => (body, ""),
                };
                let tag_name = tag_name_raw.to_ascii_lowercase();

                if !tag_name.is_empty() && is_known_html_tag(&tag_name) {
                    i += rel_end + 1;
                    match (tag_name.as_str(), is_closing) {
                        ("pre", false) => {
                            in_pre = true;
                            push_text("\n```\n", &mut out, &mut current_cell, false);
                        }
                        ("pre", true) => {
                            in_pre = false;
                            push_text("\n```\n", &mut out, &mut current_cell, false);
                        }
                        ("code" | "tt", false) => {
                            if !in_pre {
                                in_code = true;
                                push_text("`", &mut out, &mut current_cell, false);
                            }
                        }
                        ("code" | "tt", true) => {
                            if !in_pre {
                                in_code = false;
                                push_text("`", &mut out, &mut current_cell, false);
                            }
                        }
                        ("a", false) => {
                            let resolved = if !in_pre && !in_code {
                                extract_href_attr(attrs).and_then(|h| resolve_bazel_doc_href(&h))
                            } else {
                                None
                            };
                            if resolved.is_some() {
                                push_text("[", &mut out, &mut current_cell, false);
                            }
                            link_stack.push(resolved);
                        }
                        ("a", true) => {
                            if let Some(Some(url)) = link_stack.pop() {
                                let suffix = format!("]({url})");
                                push_text(&suffix, &mut out, &mut current_cell, false);
                            }
                        }
                        ("b" | "strong", _) => {
                            if !in_pre && !in_code {
                                push_text("**", &mut out, &mut current_cell, false);
                            }
                        }
                        ("i" | "em" | "var", _) => {
                            if !in_pre && !in_code {
                                push_text("*", &mut out, &mut current_cell, false);
                            }
                        }
                        ("br", _) => {
                            push_text("\n", &mut out, &mut current_cell, false);
                        }
                        ("p", false) => {
                            if current_cell.is_none() {
                                out.push_str("\n\n");
                            } else {
                                push_text(" ", &mut out, &mut current_cell, false);
                            }
                        }
                        ("p", true) => {
                            if current_cell.is_none() {
                                out.push('\n');
                            }
                        }
                        ("hr", _) => {
                            push_text("\n---\n", &mut out, &mut current_cell, false);
                        }
                        ("ul" | "ol" | "dl", false | true) => {
                            if current_cell.is_none() {
                                out.push('\n');
                            }
                        }
                        ("li", false) => {
                            if current_cell.is_none() {
                                out.push_str("\n- ");
                            } else {
                                push_text("; ", &mut out, &mut current_cell, false);
                            }
                        }
                        ("dt", false) => {
                            push_text("\n- **", &mut out, &mut current_cell, false);
                        }
                        ("dt", true) => {
                            push_text("**", &mut out, &mut current_cell, false);
                        }
                        ("dd", false) => {
                            push_text(": ", &mut out, &mut current_cell, false);
                        }
                        ("h1" | "h2" | "h3", false) => {
                            push_text("\n### ", &mut out, &mut current_cell, false);
                        }
                        ("h4" | "h5" | "h6", false) => {
                            push_text("\n#### ", &mut out, &mut current_cell, false);
                        }
                        ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => {
                            push_text("\n", &mut out, &mut current_cell, false);
                        }
                        ("table", false) => {
                            in_table = true;
                            table_rows.clear();
                            current_row.clear();
                            current_cell = None;
                        }
                        ("table", true) => {
                            if let Some(cell) = current_cell.take() {
                                current_row.push(cell);
                            }
                            if !current_row.is_empty() {
                                table_rows.push((
                                    current_row_is_header,
                                    std::mem::take(&mut current_row),
                                ));
                            }
                            flush_table(&mut table_rows, &mut out);
                            in_table = false;
                        }
                        ("tr", false) if in_table => {
                            current_row.clear();
                            current_row_is_header = false;
                        }
                        ("tr", true) if in_table => {
                            if let Some(cell) = current_cell.take() {
                                current_row.push(cell);
                            }
                            if !current_row.is_empty() {
                                table_rows.push((
                                    current_row_is_header,
                                    std::mem::take(&mut current_row),
                                ));
                            }
                        }
                        ("th", false) if in_table => {
                            current_row_is_header = true;
                            current_cell = Some(String::new());
                        }
                        ("td", false) if in_table => {
                            current_cell = Some(String::new());
                        }
                        ("th" | "td", true) if in_table => {
                            if let Some(cell) = current_cell.take() {
                                current_row.push(cell);
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
            }
            push_text("<", &mut out, &mut current_cell, false);
            i += 1;
            continue;
        }

        let next_lt = text[i..].find('<').map_or(text.len(), |off| i + off);
        let chunk = &text[i..next_lt];
        push_text(chunk, &mut out, &mut current_cell, true);
        i = next_lt;
    }

    if in_table {
        if let Some(cell) = current_cell.take() {
            current_row.push(cell);
        }
        if !current_row.is_empty() {
            table_rows.push((current_row_is_header, current_row));
        }
        flush_table(&mut table_rows, &mut out);
    }

    collapse_blank_lines(&out)
}

fn maybe_strip_iterable_or_dict(type_ref: TypeRef) -> TypeRef {
    match type_ref {
        TypeRef::Name(name, Some(args)) => match (args.len(), name.as_str()) {
            (1, "Iterable" | "Sequence" | "list") => args[0].clone(),
            (2, "dict") => args[1].clone(),
            _ => TypeRef::Name(name, Some(args)),
        },
        _ => type_ref,
    }
}

fn normalize_singular_type_name(name: &str) -> &str {
    match name.trim() {
        "String" | "strings" | "str" => "string",
        "integer" | "Integer" | "ints" => "int",
        "Boolean" | "boolean" | "bools" => "bool",
        "label" | "Labels" | "labels" => "Label",
        "Files" | "files" => "File",
        "Targets" | "targets" => "Target",
        "Providers" | "providers" | "provider" | "Provider" => "Provider",
        "Infos" | "infos" | "Info" | "NativeInfo" => "Info",
        "entries" => "entry",
        "directories" => "directory",
        "dictionaries" | "Dictionary" => "dict",
        "sequences" | "Sequence" => "Sequence",
        "lists" | "List" => "list",
        "tuples" => "tuple",
        "depsets" | "Depset" => "depset",
        "transitions" => "transition",
        "NoneType" => "None",
        "Actions" => "actions",
        "anything" | "Object" | "object" | "unbound" => "Any",
        other => other,
    }
}

fn parse_type_ref(text: &str) -> TypeRef {
    let text = normalize_doc(text, true);
    let mut type_refs = text
        .split("; or ")
        .flat_map(|part| part.split(", or "))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            // Preserve nested generics like "sequence of sequences of providers"
            // and "dict of strings to list of Labels".
            if let Some((head, tail)) = part.split_once(" of ") {
                let tail_trimmed = tail.trim();
                let head_trimmed = head.trim();
                if matches!(
                    head_trimmed,
                    "Dict" | "dict" | "dicts" | "Dictionary" | "dictionaries"
                ) && let Some((k, v)) = tail_trimmed.split_once(" to ")
                {
                    let k = k.trim();
                    let k = normalize_singular_type_name(k.strip_suffix('s').unwrap_or(k));
                    let v = v.trim();
                    return TypeRef::Name(
                        Name::new_inline("dict"),
                        Some(vec![parse_type_ref(k), parse_type_ref(v)].into_boxed_slice()),
                    );
                }
                let elem_ref = if tail_trimmed.contains(" of ") {
                    parse_type_ref(tail_trimmed)
                } else {
                    let singular = if let Some(s) = tail_trimmed.strip_suffix("ies") {
                        match tail_trimmed {
                            "dictionaries" => "dict",
                            "directories" => "directory",
                            "entries" => "entry",
                            _ => s,
                        }
                    } else if let Some(stripped) = tail_trimmed.strip_suffix('s') {
                        match tail_trimmed {
                            "bytes" | "actions" | "runfiles" => tail_trimmed,
                            _ => stripped,
                        }
                    } else {
                        tail_trimmed
                    };
                    parse_type_ref(singular)
                };
                return match head_trimmed {
                    "Iterable" | "iterable" | "iterables" | "set" | "sets" => TypeRef::Name(
                        Name::new_inline("Iterable"),
                        Some(vec![elem_ref].into_boxed_slice()),
                    ),
                    "Sequence" | "sequence" | "sequences" => TypeRef::Name(
                        Name::new_inline("Sequence"),
                        Some(vec![elem_ref].into_boxed_slice()),
                    ),
                    "List" | "list" | "lists" => TypeRef::Name(
                        Name::new_inline("list"),
                        Some(vec![elem_ref].into_boxed_slice()),
                    ),
                    "tuple" | "Tuple" | "tuples" => TypeRef::Name(
                        Name::new_inline("tuple"),
                        Some(vec![elem_ref, TypeRef::Ellipsis].into_boxed_slice()),
                    ),
                    "Depset" | "depset" | "depsets" => TypeRef::Name(
                        Name::new_inline("depset"),
                        Some(vec![elem_ref].into_boxed_slice()),
                    ),
                    "Dict" | "dict" | "dicts" | "Dictionary" | "dictionaries" => TypeRef::Name(
                        Name::new_inline("dict"),
                        Some(vec![TypeRef::from_str_opt("string"), elem_ref].into_boxed_slice()),
                    ),
                    other => TypeRef::from_str_opt(normalize_singular_type_name(other)),
                };
            }

            let normalized = normalize_singular_type_name(part);
            match normalized {
                "Iterable" | "iterable" | "set" => type_ref_with_single_arg("Iterable", None),
                "Sequence" | "sequence" => type_ref_with_single_arg("Sequence", None),
                "list" => type_ref_with_single_arg("list", None),
                "depset" => TypeRef::from_str_opt("depset"),
                "dict" => TypeRef::Name(
                    Name::new_inline("dict"),
                    Some(
                        vec![TypeRef::from_str_opt("string"), TypeRef::Unknown].into_boxed_slice(),
                    ),
                ),
                other => TypeRef::from_str_opt(other),
            }
        })
        .collect::<Vec<_>>();

    if type_refs.is_empty() {
        TypeRef::Unknown
    } else if type_refs.len() == 1 {
        type_refs.pop().unwrap()
    } else {
        TypeRef::Union(type_refs)
    }
}

fn type_ref_with_single_arg(name: &str, element: Option<&str>) -> TypeRef {
    TypeRef::Name(
        Name::from_str(name),
        Some(vec![element.map_or(TypeRef::Unknown, parse_type_ref)].into_boxed_slice()),
    )
}

pub(crate) fn collect_iterable_elem_tys(ty: &Ty, out: &mut Vec<Ty>) {
    let push_concrete = |elem: &Ty, out: &mut Vec<Ty>| {
        let widened = elem.widen();
        if !matches!(
            widened.kind(),
            TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never | TyKind::None
        ) {
            out.push(widened);
        }
    };
    match ty.kind() {
        TyKind::List(elem)
        | TyKind::Depset(elem)
        | TyKind::Tuple(Tuple::Variable(elem))
        | TyKind::Protocol(Protocol::Iterable(elem) | Protocol::Sequence(elem)) => {
            push_concrete(elem, out);
        }
        TyKind::Tuple(Tuple::Simple(elems)) => {
            for elem in elems {
                push_concrete(elem, out);
            }
        }
        TyKind::Range => out.push(Ty::int()),
        TyKind::Union(tys) => {
            for variant in tys {
                if !matches!(variant.kind(), TyKind::None) {
                    collect_iterable_elem_tys(variant, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_depset_elem_tys(ty: &Ty, out: &mut Vec<Ty>) {
    match ty.kind() {
        TyKind::Depset(elem) => {
            let widened = elem.widen();
            if !matches!(
                widened.kind(),
                TyKind::Unknown | TyKind::Any | TyKind::Unbound | TyKind::Never | TyKind::None
            ) {
                out.push(widened);
            }
        }
        TyKind::Union(tys) => {
            for variant in tys {
                collect_depset_elem_tys(variant, out);
            }
        }
        _ => {}
    }
}

fn maybe_field_type_ref_override(typ: &str, field: &str) -> Option<TypeRef> {
    let type_ref = match (typ, field) {
        ("ctx", "executable" | "file" | "outputs") => TypeRef::Name(
            Name::new_inline("struct"),
            Some(vec![TypeRef::Name(Name::new_inline("File"), None)].into_boxed_slice()),
        ),

        ("ctx", "files") => TypeRef::Name(
            Name::new_inline("struct"),
            Some(
                vec![TypeRef::Name(
                    Name::new_inline("list"),
                    Some(vec![TypeRef::Name(Name::new_inline("File"), None)].into_boxed_slice()),
                )]
                .into_boxed_slice(),
            ),
        ),
        ("DefaultInfo" | "runfiles", "files") => type_ref_with_single_arg("depset", Some("File")),
        ("runfiles", "empty_filenames") => type_ref_with_single_arg("depset", Some("string")),
        ("runfiles", "symlinks" | "root_symlinks") => {
            type_ref_with_single_arg("depset", Some("SymlinkEntry"))
        }
        _ => return None,
    };

    Some(type_ref)
}

fn merge_rule_attributes(
    base: &[(Name, Option<Attribute>)],
    child: RuleAttributes,
) -> RuleAttributes {
    let mut attrs = base.to_vec();
    for (name, attr) in child.attrs {
        if let Some(existing) = attrs.iter_mut().find(|(n, _)| *n == name) {
            existing.1 = attr;
        } else {
            attrs.push((name, attr));
        }
    }
    RuleAttributes {
        attrs,
        expr: child.expr,
    }
}

fn attr_kind_from_type_ref(type_ref: &TypeRef) -> AttributeKind {
    match type_ref {
        TypeRef::Name(name, args) => match name.as_str() {
            "bool" => AttributeKind::Bool,
            "int" => AttributeKind::Int,
            "string" => AttributeKind::String,
            "Label" => AttributeKind::Label,
            "list" | "Sequence" | "Iterable" => match args.as_deref() {
                Some([TypeRef::Name(inner, None)]) => match inner.as_str() {
                    "int" => AttributeKind::IntList,
                    "Label" => AttributeKind::LabelList,
                    _ => AttributeKind::StringList,
                },
                _ => AttributeKind::StringList,
            },
            "dict" => AttributeKind::StringDict,
            _ => AttributeKind::String,
        },
        _ => AttributeKind::String,
    }
}

fn attrs_from_dict_literal(db: &dyn Db, lit: &DictLiteral, allow_none: bool) -> RuleAttributes {
    RuleAttributes {
        attrs: lit
            .known_keys
            .iter()
            .filter_map(|(name, ty)| match ty.kind() {
                TyKind::Attribute(Some(attr)) => {
                    Some((Name::from_str(name.value(db)), Some(attr.clone())))
                }
                TyKind::Union(tys) => tys
                    .iter()
                    .find_map(|t| match t.kind() {
                        TyKind::Attribute(Some(attr)) => Some(attr.clone()),
                        _ => None,
                    })
                    .map(|attr| (Name::from_str(name.value(db)), Some(attr))),
                TyKind::None if allow_none => Some((Name::from_str(name.value(db)), None)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        expr: lit.expr,
    }
}

pub fn audit_builtin_type_refs(db: &dyn Db) -> Vec<String> {
    let mut unresolved = std::collections::BTreeSet::new();
    let check_ref =
        |source: &str, type_ref: &TypeRef, unresolved: &mut std::collections::BTreeSet<String>| {
            let (_, errs) = crate::typeck::resolve_builtin_type_ref(db, type_ref);
            for err in errs {
                unresolved.insert(format!("{err} (from {source}: {type_ref})"));
            }
        };
    let check_fn = |label: &str,
                    func: &BuiltinFunction,
                    unresolved: &mut std::collections::BTreeSet<String>| {
        for param in func.params(db) {
            let param_ref = match param {
                BuiltinFunctionParam::Simple { type_ref, .. }
                | BuiltinFunctionParam::ArgsList { type_ref, .. }
                | BuiltinFunctionParam::KwargsDict { type_ref, .. } => type_ref,
            };
            check_ref(label, param_ref, unresolved);
        }
        check_ref(label, func.ret_type_ref(db), unresolved);
    };

    let globals = builtin_globals(db);
    for (name, api) in [
        ("bzl", globals.bzl_globals(db)),
        ("module", globals.bzlmod_globals(db)),
        ("repo", globals.repo_globals(db)),
        ("workspace", globals.workspace_globals(db)),
        ("cquery", globals.cquery_globals(db)),
        ("vendor", globals.vendor_globals(db)),
    ] {
        for (fn_name, func) in &api.functions {
            check_fn(&format!("{name}.{fn_name}"), func, &mut unresolved);
        }
        for (var_name, type_ref) in &api.variables {
            check_ref(&format!("{name}.{var_name}"), type_ref, &mut unresolved);
        }
    }

    let types = builtin_types(db);
    for (ty_name, ty) in types.types(db) {
        match ty.kind() {
            TyKind::BuiltinType(bt, _) => {
                for field in bt.fields(db) {
                    check_ref(
                        &format!("{ty_name}.{}", field.name.as_str()),
                        &field.type_ref,
                        &mut unresolved,
                    );
                }
                for method in bt.methods(db) {
                    check_fn(
                        &format!("{ty_name}.{}", method.name(db).as_str()),
                        method,
                        &mut unresolved,
                    );
                }
                if let Some((idx_ty, ret_ty)) = bt.indexable_by(db) {
                    check_ref(&format!("{ty_name}[idx]"), &idx_ty, &mut unresolved);
                    check_ref(&format!("{ty_name}[ret]"), &ret_ty, &mut unresolved);
                }
            }
            TyKind::ProviderInstance(Provider::Builtin(p)) => {
                for field in p.fields(db) {
                    check_ref(
                        &format!("{ty_name}.{}", field.name.as_str()),
                        &field.type_ref,
                        &mut unresolved,
                    );
                }
                for param in p.params(db) {
                    let param_ref = match param {
                        BuiltinFunctionParam::Simple { type_ref, .. }
                        | BuiltinFunctionParam::ArgsList { type_ref, .. }
                        | BuiltinFunctionParam::KwargsDict { type_ref, .. } => type_ref,
                    };
                    check_ref(&format!("{ty_name}()"), param_ref, &mut unresolved);
                }
            }
            _ => {}
        }
    }

    unresolved.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_doc_text() {
        assert_eq!(normalize_doc_text("int").as_str(), "int");
        assert_eq!(normalize_doc_text("<a>int</a>").as_str(), "int");
        assert_eq!(
            normalize_doc_text("<a>int</a>; or <a>string</a>").as_str(),
            "int; or string"
        );
    }

    #[test]
    fn test_html_to_markdown_normalization() {
        assert_eq!(
            normalize_doc_text(
                r#"See <a href="../builtins/depset.html#to_list">to_list</a> and <a href="/docs/user-manual#flag--copt">--copt</a>."#
            ),
            "See [to_list](https://bazel.build/rules/lib/builtins/depset#to_list) and [--copt](https://bazel.build/docs/user-manual#flag--copt)."
        );
        assert_eq!(
            normalize_doc_text(
                "Use <b>foo</b>, <i>bar</i>, and <code>//&lt;package&gt;:&lt;target&gt;</code> &mdash; &#123;ok&#125;."
            ),
            "Use **foo**, *bar*, and `//<package>:<target>` — {ok}."
        );
        assert_eq!(
            normalize_doc_text("Syntax: //&lt;package&gt; or <package>"),
            "Syntax: //<package> or <package>"
        );
        assert_eq!(
            normalize_doc_text("Items:<ul><li>one</li><li>two</li></ul>"),
            "Items:\n\n- one\n- two"
        );
        assert_eq!(
            normalize_doc_text(
                "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>"
            ),
            "| A | B |\n| --- | --- |\n| 1 | 2 |"
        );
        assert_eq!(
            normalize_doc_text("<pre>x = 1 &lt; 2</pre>"),
            "```\nx = 1 < 2\n```"
        );
    }

    #[test]
    fn test_parse_type_ref_nested_and_aliases() {
        assert_eq!(
            parse_type_ref("sequence of providers; or sequence of sequences of providers")
                .to_string(),
            "Sequence[Provider] | Sequence[Sequence[Provider]]"
        );
        assert_eq!(
            parse_type_ref("dict of strings to list of Labels").to_string(),
            "dict[string, list[Label]]"
        );
        assert_eq!(
            parse_type_ref("tuple of strings").to_string(),
            "tuple[string, ...]"
        );
        assert_eq!(
            parse_type_ref("bool, or integer, or unbound").to_string(),
            "bool | int | Any"
        );
        assert_eq!(parse_type_ref("set of Files").to_string(), "Iterable[File]");
    }
}
