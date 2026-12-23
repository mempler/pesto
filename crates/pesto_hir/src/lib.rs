use std::sync::Arc;

use def::Function;
use def::LoadItemId;
use def::Stmt;
use def::resolver::Resolver;
use def::scope;
use def::scope::FunctionDef;
use def::scope::ParameterDef;
use def::scope::module_scopes;
use pesto_bazel::APIContext;
use pesto_bazel::Builtins;
use pesto_common::Diagnostic;
use pesto_common::Diagnostics;
use pesto_common::File;
use pesto_common::FileId;
use pesto_common::InFile;
use pesto_common::Parse;
use pesto_common::parse;
use pesto_syntax::T;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstPtr;
use pesto_syntax::ast::SyntaxNodePtr;
use smallvec::SmallVec;
use typeck::Field;
use typeck::Macro;
use typeck::Provider;
use typeck::Rule;
use typeck::RuleKind;
use typeck::RuleParam;
use typeck::Subrule;
use typeck::Substitution;
use typeck::TagClass;
use typeck::TagParam;
use typeck::Tuple;
use typeck::builtins::APIGlobals;
use typeck::builtins::BuiltinFunction;
use typeck::builtins::BuiltinFunctionParam;
use typeck::builtins::BuiltinProvider;
use typeck::builtins::builtin_globals;
use typeck::builtins::builtin_providers_query;
use typeck::builtins::builtin_types;
use typeck::builtins::common_attributes_query;
use typeck::intrinsics::IntrinsicClass;
use typeck::intrinsics::IntrinsicFunction;
use typeck::intrinsics::IntrinsicFunctionParam;
use typeck::intrinsics::intrinsic_field_types;
use typeck::intrinsics::intrinsic_functions;
use typeck::intrinsics::intrinsic_types;
use typeck::resolve_builtin_type_ref;
use typeck::resolve_type_ref;
use typeck::with_tcx;

use crate::def::ExprId;
use crate::def::Module;
use crate::def::ModuleSourceMap;
pub use crate::def::Name;
pub use crate::display::DisplayWithDb;
pub use crate::display::DisplayWithDbWrapper;
pub use crate::test_database::Fixture;
pub use crate::typeck::Cancelled;
pub use crate::typeck::GlobalContext;
pub use crate::typeck::InferenceOptions;
pub use crate::typeck::Ty;
pub use crate::typeck::TyContext;
use crate::typeck::TyKind;
use crate::typeck::TypeRef;
pub use crate::typeck::builtins::BuiltinDefs;
pub use crate::typeck::builtins::audit_builtin_type_refs;
pub use crate::typeck::evidence::ConstraintSource;
pub(crate) use crate::typeck::evidence::ParamEvidence;

mod def;
mod display;
mod test_database;
mod typeck;

#[salsa::tracked]
pub(crate) struct ModuleInfo {
    pub file: File,
    #[return_ref]
    pub module: Module,
    #[return_ref]
    pub source_map: ModuleSourceMap,
}

#[salsa::jar(db = Db)]
pub struct Jar(
    lower,
    ModuleInfo,
    def::LoadStmt,
    def::InternedString,
    def::codeflow::CodeFlowGraphResult,
    def::codeflow::code_flow_graph,
    scope::ModuleScopes,
    module_scopes,
    scope::module_scopes_query,
    BuiltinDefs,
    BuiltinFunction,
    typeck::builtins::BuiltinGlobals,
    BuiltinProvider,
    typeck::builtins::BuiltinProviders,
    typeck::builtins::BuiltinType,
    typeck::builtins::BuiltinTypes,
    typeck::builtins::builtin_globals_query,
    builtin_providers_query,
    typeck::builtins::builtin_types_query,
    typeck::builtins::CommonAttributes,
    common_attributes_query,
    typeck::fallback_label_type,
    typeck::intrinsics::Intrinsics,
    IntrinsicClass,
    typeck::intrinsics::IntrinsicFieldTypes,
    IntrinsicFunction,
    typeck::intrinsics::IntrinsicFunctions,
    intrinsic_types,
    intrinsic_field_types,
    intrinsic_functions,
);

/// Documentation for the `Target` type defined by Bazel.
/// TODO(withered-magic): Find a better place to put this.
const TARGET_DOC: &str = "The BUILD target for a dependency. Appears in the fields of `ctx.attr` corresponding to dependency attributes (`label` or `label_list`).";

pub trait Db: salsa::DbWithJar<Jar> + pesto_common::Db {
    fn gcx(&self) -> &GlobalContext;
    fn set_builtin_defs(&mut self, builtins: Builtins, rules: Builtins);
    fn get_builtin_defs(&self) -> BuiltinDefs;
    fn set_bazel_prelude_file(&mut self, file_id: FileId);
    fn get_bazel_prelude_file(&self) -> Option<FileId>;
    fn set_all_workspace_targets(&mut self, targets: Vec<String>);
    fn get_all_workspace_targets(&self) -> Arc<Vec<String>>;
}

/// Return the diagnostics accumulated by Salsa queries on the given file.
/// This does not include diagnostics from type inference, which are reported
/// by [`typeck::TyContext`] instead.
pub fn diagnostics_for_file(db: &dyn Db, file: File) -> impl Iterator<Item = Diagnostic> {
    module_scopes::accumulated::<Diagnostics>(db, file).into_iter()
}

pub struct Semantics<'a> {
    pub db: &'a dyn Db,
}

/// Context bucket for global Bazel builtins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BuiltinGlobalContext {
    Bzl,
    Module,
    Repo,
    Workspace,
    Cquery,
    Vendor,
}

impl BuiltinGlobalContext {
    pub fn doc_url(self, symbol: &str) -> String {
        let page = match self {
            Self::Bzl => "bzl",
            Self::Module => "module",
            Self::Repo => "repo",
            Self::Workspace => "workspace",
            Self::Cquery => "cquery",
            Self::Vendor => "vendor",
        };
        format!("https://bazel.build/rules/lib/globals/{page}#{symbol}")
    }
}

/// Logical destination for a builtin Bazel or Starlark symbol.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BuiltinTarget {
    GlobalFunction {
        context: BuiltinGlobalContext,
        name: String,
        param: Option<String>,
    },
    GlobalVariable {
        context: BuiltinGlobalContext,
        name: String,
    },
    IntrinsicFunction {
        name: String,
        param: Option<String>,
    },
    Type {
        name: String,
        member: Option<String>,
        param: Option<String>,
    },
    Provider {
        name: String,
        field: Option<String>,
        param: Option<String>,
    },
    CommonRuleAttribute {
        is_repository: bool,
        name: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinParamInfo {
    pub name: String,
    pub type_display: String,
    pub default_value: Option<String>,
    pub doc: String,
    pub is_args_list: bool,
    pub is_kwargs_dict: bool,
    pub is_mandatory: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinFuncInfo {
    pub name: String,
    pub parent_type: Option<String>,
    pub params: Vec<BuiltinParamInfo>,
    pub ret_type_display: String,
    pub doc: String,
    pub doc_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinFieldInfo {
    pub name: String,
    pub type_display: String,
    pub doc: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinTypeInfo {
    pub name: String,
    pub doc: String,
    pub doc_url: Option<String>,
    pub fields: Vec<BuiltinFieldInfo>,
    pub methods: Vec<BuiltinFuncInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinProviderInfo {
    pub name: String,
    pub doc: String,
    pub doc_url: Option<String>,
    pub params: Vec<BuiltinParamInfo>,
    pub fields: Vec<BuiltinFieldInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinGlobalsInfo {
    pub functions: Vec<BuiltinFuncInfo>,
    pub variables: Vec<BuiltinFieldInfo>,
}

fn builtin_type_doc_url(name: &str) -> String {
    let section = match name {
        "attr" | "native" => "toplevel",
        "string" | "list" | "dict" | "bool" | "int" | "float" | "range" | "tuple" => "core",
        _ => "builtins",
    };
    format!("https://bazel.build/rules/lib/{section}/{name}")
}

fn builtin_member_doc_url(parent: &str, member: &str) -> String {
    format!("{}#{member}", builtin_type_doc_url(parent))
}

fn builtin_provider_doc_url(name: &str) -> String {
    format!("https://bazel.build/rules/lib/providers/{name}")
}

fn normalize_builtin_type_name(name: &str) -> &str {
    match name {
        "str" => "string",
        other => other,
    }
}

fn is_intrinsic_type_name(name: &str) -> bool {
    matches!(
        normalize_builtin_type_name(name),
        "string"
            | "bytes"
            | "list"
            | "dict"
            | "struct"
            | "Attribute"
            | "bool"
            | "int"
            | "float"
            | "range"
            | "tuple"
    )
}

fn intrinsic_class_for_name(db: &dyn Db, name: &str) -> Option<IntrinsicClass> {
    let intrinsics = intrinsic_types(db);
    match normalize_builtin_type_name(name) {
        "string" => Some(intrinsics.string_base_class(db)),
        "bytes" => Some(intrinsics.bytes_base_class(db)),
        "list" => Some(intrinsics.list_base_class(db)),
        "dict" => Some(intrinsics.dict_base_class(db)),
        "depset" => Some(intrinsics.depset_base_class(db)),
        _ => None,
    }
}

fn find_intrinsic_method_parent(db: &dyn Db, func: IntrinsicFunction) -> Option<&'static str> {
    let name = func.name(db);
    if intrinsic_functions(db).functions(db).get(&name).copied() == Some(func) {
        return None;
    }
    let intrinsics = intrinsic_types(db);
    for (class_name, class) in [
        ("string", intrinsics.string_base_class(db)),
        ("bytes", intrinsics.bytes_base_class(db)),
        ("list", intrinsics.list_base_class(db)),
        ("dict", intrinsics.dict_base_class(db)),
        ("depset", intrinsics.depset_base_class(db)),
    ] {
        let subst = Substitution::new_identity(class.num_vars(db));
        for binder in intrinsic_field_types(db, class).field_tys(db) {
            let ty = binder.substitute(&subst);
            if matches!(ty.kind(), TyKind::IntrinsicFunction(f, _) if *f == func) {
                return Some(class_name);
            }
        }
    }
    None
}

fn resolve_global_context_for_file(
    db: &dyn Db,
    file: File,
    name: &str,
    is_func: bool,
) -> BuiltinGlobalContext {
    let globals = builtin_globals(db);
    let contains = |api: &APIGlobals| {
        if is_func {
            api.functions.contains_key(name)
        } else {
            api.variables.contains_key(name)
        }
    };
    match file.api_context(db) {
        APIContext::Repo => BuiltinGlobalContext::Repo,
        APIContext::Cquery => BuiltinGlobalContext::Cquery,
        APIContext::Vendor => BuiltinGlobalContext::Vendor,
        APIContext::Module => {
            if contains(globals.bzlmod_globals(db)) {
                BuiltinGlobalContext::Module
            } else {
                BuiltinGlobalContext::Bzl
            }
        }
        APIContext::Workspace => {
            if contains(globals.workspace_globals(db)) {
                BuiltinGlobalContext::Workspace
            } else {
                BuiltinGlobalContext::Bzl
            }
        }
        _ => BuiltinGlobalContext::Bzl,
    }
}

fn builtin_param_info(param: &BuiltinFunctionParam) -> BuiltinParamInfo {
    match param {
        BuiltinFunctionParam::Simple {
            name,
            type_ref,
            doc,
            default_value,
            is_mandatory,
            ..
        } => BuiltinParamInfo {
            name: name.as_str().to_string(),
            type_display: type_ref.to_string(),
            default_value: default_value.clone(),
            doc: doc.clone(),
            is_args_list: false,
            is_kwargs_dict: false,
            is_mandatory: *is_mandatory,
        },
        BuiltinFunctionParam::ArgsList {
            name,
            type_ref,
            doc,
        } => BuiltinParamInfo {
            name: name.as_str().to_string(),
            type_display: type_ref.to_string(),
            default_value: None,
            doc: doc.clone(),
            is_args_list: true,
            is_kwargs_dict: false,
            is_mandatory: false,
        },
        BuiltinFunctionParam::KwargsDict {
            name,
            type_ref,
            doc,
        } => BuiltinParamInfo {
            name: name.as_str().to_string(),
            type_display: type_ref.to_string(),
            default_value: None,
            doc: doc.clone(),
            is_args_list: false,
            is_kwargs_dict: true,
            is_mandatory: false,
        },
    }
}

fn builtin_func_info(
    db: &dyn Db,
    func: BuiltinFunction,
    global_ctx: Option<BuiltinGlobalContext>,
) -> BuiltinFuncInfo {
    let name = func.name(db).as_str().to_string();
    let parent_type = func.parent_type(db).clone();
    let doc_url = match (&parent_type, global_ctx) {
        (Some(parent), _) => Some(builtin_member_doc_url(parent, &name)),
        (None, Some(ctx)) => Some(ctx.doc_url(&name)),
        (None, None) => Some(BuiltinGlobalContext::Bzl.doc_url(&name)),
    };
    BuiltinFuncInfo {
        name,
        parent_type,
        params: func.params(db).iter().map(builtin_param_info).collect(),
        ret_type_display: func.ret_type_ref(db).to_string(),
        doc: func.doc(db).clone(),
        doc_url,
    }
}

fn intrinsic_func_info(
    db: &dyn Db,
    func: IntrinsicFunction,
    parent_type: Option<&str>,
) -> BuiltinFuncInfo {
    let name = func.name(db).as_str().to_string();
    let raw_params = func.params(db);
    let positional_count = raw_params
        .iter()
        .filter(|p| matches!(p, IntrinsicFunctionParam::Positional { .. }))
        .count();
    let params = raw_params
        .iter()
        .enumerate()
        .map(|(idx, param)| match param {
            IntrinsicFunctionParam::Positional { ty, optional } => BuiltinParamInfo {
                name: if positional_count == 1 {
                    "x".to_string()
                } else {
                    format!("x{idx}")
                },
                type_display: ty.display(db).to_string(),
                default_value: optional.then(|| "None".to_string()),
                doc: String::new(),
                is_args_list: false,
                is_kwargs_dict: false,
                is_mandatory: !*optional,
            },
            IntrinsicFunctionParam::Keyword {
                name,
                ty,
                deprecated,
            } => BuiltinParamInfo {
                name: name.as_str().to_string(),
                type_display: ty.display(db).to_string(),
                default_value: Some("None".to_string()),
                doc: if *deprecated {
                    "Deprecated.".to_string()
                } else {
                    String::new()
                },
                is_args_list: false,
                is_kwargs_dict: false,
                is_mandatory: false,
            },
            IntrinsicFunctionParam::ArgsList { ty } => BuiltinParamInfo {
                name: "args".to_string(),
                type_display: ty.display(db).to_string(),
                default_value: None,
                doc: String::new(),
                is_args_list: true,
                is_kwargs_dict: false,
                is_mandatory: false,
            },
            IntrinsicFunctionParam::KwargsDict => BuiltinParamInfo {
                name: "kwargs".to_string(),
                type_display: "Any".to_string(),
                default_value: None,
                doc: String::new(),
                is_args_list: false,
                is_kwargs_dict: true,
                is_mandatory: false,
            },
        })
        .collect();
    let doc_url = parent_type.map_or_else(
        || Some(format!("https://bazel.build/rules/lib/globals/all#{name}")),
        |parent| Some(builtin_member_doc_url(parent, &name)),
    );
    BuiltinFuncInfo {
        name,
        parent_type: parent_type.map(ToString::to_string),
        params,
        ret_type_display: func.ret_ty(db).display(db).to_string(),
        doc: func.doc(db).clone(),
        doc_url,
    }
}

fn intrinsic_class_methods(
    db: &dyn Db,
    class_name: &str,
    class: IntrinsicClass,
) -> Vec<BuiltinFuncInfo> {
    let subst = Substitution::new_identity(class.num_vars(db));
    let mut methods: Vec<BuiltinFuncInfo> = intrinsic_field_types(db, class)
        .field_tys(db)
        .iter()
        .filter_map(|binder| {
            let ty = binder.substitute(&subst);
            match ty.kind() {
                TyKind::IntrinsicFunction(func, _) => {
                    Some(intrinsic_func_info(db, *func, Some(class_name)))
                }
                _ => None,
            }
        })
        .collect();
    methods.sort_by(|a, b| a.name.cmp(&b.name));
    methods
}

fn intrinsic_type_doc(name: &str) -> &'static str {
    match name {
        "string" => "An immutable sequence of Unicode characters (or code units).",
        "bytes" => "An immutable sequence of bytes (integers in 0..255).",
        "list" => "A mutable, ordered sequence of values.",
        "dict" => "A mutable mapping from hashable keys to values.",
        "struct" => "An immutable container with named fields created by `struct(...)`.",
        "Attribute" => "A rule attribute descriptor returned by functions on `attr`.",
        "bool" => "A Boolean value (`True` or `False`).",
        "int" => "An arbitrary-precision signed integer.",
        "float" => "A 64-bit IEEE 754 floating-point number.",
        "range" => "An immutable sequence of integers produced by `range(...)`.",
        "tuple" => "An immutable, ordered sequence of values.",
        _ => "",
    }
}

fn builtin_provider_info(db: &dyn Db, bp: BuiltinProvider) -> BuiltinProviderInfo {
    let name = bp.name(db).as_str().to_string();
    let doc_url = Some(builtin_provider_doc_url(&name));
    let mut fields: Vec<BuiltinFieldInfo> = bp
        .fields(db)
        .iter()
        .map(|f| BuiltinFieldInfo {
            name: f.name.as_str().to_string(),
            type_display: f.type_ref.to_string(),
            doc: f.doc.clone(),
        })
        .collect();
    fields.sort_by(|a, b| a.name.cmp(&b.name));
    BuiltinProviderInfo {
        name,
        doc: bp.doc(db).clone(),
        doc_url,
        params: bp.params(db).iter().map(builtin_param_info).collect(),
        fields,
    }
}

impl<'a> Semantics<'a> {
    pub fn new(db: &'a dyn Db) -> Self {
        Self { db }
    }

    pub fn builtin_globals_info(&self, context: BuiltinGlobalContext) -> BuiltinGlobalsInfo {
        let globals = builtin_globals(self.db);
        let api = match context {
            BuiltinGlobalContext::Bzl => globals.bzl_globals(self.db),
            BuiltinGlobalContext::Module => globals.bzlmod_globals(self.db),
            BuiltinGlobalContext::Repo => globals.repo_globals(self.db),
            BuiltinGlobalContext::Workspace => globals.workspace_globals(self.db),
            BuiltinGlobalContext::Cquery => globals.cquery_globals(self.db),
            BuiltinGlobalContext::Vendor => globals.vendor_globals(self.db),
        };
        let mut functions: Vec<BuiltinFuncInfo> = api
            .functions
            .values()
            .map(|func| builtin_func_info(self.db, *func, Some(context)))
            .collect();
        functions.sort_by(|a, b| a.name.cmp(&b.name));
        let mut variables: Vec<BuiltinFieldInfo> = api
            .variables
            .iter()
            .map(|(name, type_ref)| BuiltinFieldInfo {
                name: name.clone(),
                type_display: type_ref.to_string(),
                doc: String::new(),
            })
            .collect();
        variables.sort_by(|a, b| a.name.cmp(&b.name));
        BuiltinGlobalsInfo {
            functions,
            variables,
        }
    }

    pub fn intrinsic_functions_info(&self) -> Vec<BuiltinFuncInfo> {
        let mut functions: Vec<BuiltinFuncInfo> = intrinsic_functions(self.db)
            .functions(self.db)
            .values()
            .map(|func| intrinsic_func_info(self.db, *func, None))
            .collect();
        functions.sort_by(|a, b| a.name.cmp(&b.name));
        functions
    }

    pub fn builtin_type_info(&self, name: &str) -> Option<BuiltinTypeInfo> {
        let normalized = normalize_builtin_type_name(name);
        if normalized == "Target" {
            let mut fields: Vec<BuiltinFieldInfo> = Ty::target()
                .fields(self.db)
                .into_iter()
                .flatten()
                .map(|(field, ty)| BuiltinFieldInfo {
                    name: field.name(self.db).as_str().to_string(),
                    type_display: ty.display(self.db).to_string(),
                    doc: field.doc(self.db),
                })
                .collect();
            fields.sort_by(|a, b| a.name.cmp(&b.name));
            return Some(BuiltinTypeInfo {
                name: "Target".to_string(),
                doc: TARGET_DOC.to_string(),
                doc_url: Some(builtin_type_doc_url("Target")),
                fields,
                methods: Vec::new(),
            });
        }
        if normalized == "depset" {
            let doc = builtin_types(self.db)
                .types(self.db)
                .get("depset")
                .and_then(|ty| match ty.kind() {
                    TyKind::BuiltinType(bt, _) => Some(bt.doc(self.db).clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    "A specialized set data structure supporting efficient merging.".to_string()
                });
            let class = intrinsic_types(self.db).depset_base_class(self.db);
            return Some(BuiltinTypeInfo {
                name: "depset".to_string(),
                doc,
                doc_url: Some(builtin_type_doc_url("depset")),
                fields: Vec::new(),
                methods: intrinsic_class_methods(self.db, "depset", class),
            });
        }
        if let Some(ty) = builtin_types(self.db).types(self.db).get(normalized)
            && let TyKind::BuiltinType(bt, _) = ty.kind()
        {
            let mut fields: Vec<BuiltinFieldInfo> = bt
                .fields(self.db)
                .iter()
                .map(|f| BuiltinFieldInfo {
                    name: f.name.as_str().to_string(),
                    type_display: f.type_ref.to_string(),
                    doc: f.doc.clone(),
                })
                .collect();
            fields.sort_by(|a, b| a.name.cmp(&b.name));
            let mut methods: Vec<BuiltinFuncInfo> = bt
                .methods(self.db)
                .iter()
                .map(|m| builtin_func_info(self.db, *m, None))
                .collect();
            methods.sort_by(|a, b| a.name.cmp(&b.name));
            return Some(BuiltinTypeInfo {
                name: bt.name(self.db).as_str().to_string(),
                doc: bt.doc(self.db).clone(),
                doc_url: Some(builtin_type_doc_url(bt.name(self.db).as_str())),
                fields,
                methods,
            });
        }
        if is_intrinsic_type_name(normalized) {
            let methods = intrinsic_class_for_name(self.db, normalized)
                .map_or_default(|class| intrinsic_class_methods(self.db, normalized, class));
            return Some(BuiltinTypeInfo {
                name: normalized.to_string(),
                doc: intrinsic_type_doc(normalized).to_string(),
                doc_url: Some(builtin_type_doc_url(normalized)),
                fields: Vec::new(),
                methods,
            });
        }
        None
    }

    pub fn builtin_provider_info(&self, name: &str) -> Option<BuiltinProviderInfo> {
        let defs = self.db.get_builtin_defs();
        let bp = builtin_providers_query(self.db, defs)
            .providers(self.db)
            .get(name)
            .copied()?;
        Some(builtin_provider_info(self.db, bp))
    }

    pub fn common_rule_attributes_info(&self, is_repository: bool) -> Vec<BuiltinFieldInfo> {
        let common = common_attributes_query(self.db);
        let attrs = if is_repository {
            common.repository(self.db)
        } else {
            common.build(self.db)
        };
        attrs
            .iter()
            .map(|(name, attr)| BuiltinFieldInfo {
                name: name.as_str().to_string(),
                type_display: attr.expected_ty(self.db).display(self.db).to_string(),
                doc: attr.doc.map_or_default(|d| d.value(self.db).to_string()),
            })
            .collect()
    }

    pub fn resolve_builtin_type_or_provider_target(&self, name: &str) -> Option<BuiltinTarget> {
        if let Some(provider) = self.builtin_provider_info(name) {
            return Some(BuiltinTarget::Provider {
                name: provider.name,
                field: None,
                param: None,
            });
        }
        let info = self.builtin_type_info(name)?;
        Some(BuiltinTarget::Type {
            name: info.name,
            member: None,
            param: None,
        })
    }

    pub fn builtin_type_names(&self) -> Vec<(String, String)> {
        builtin_types(self.db)
            .types(self.db)
            .iter()
            .map(|(name, ty)| {
                let doc = match ty.kind() {
                    TyKind::BuiltinType(bt, _) => bt.doc(self.db).clone(),
                    TyKind::Provider(Provider::Builtin(bp)) => bp.doc(self.db).clone(),
                    TyKind::ProviderInstance(Provider::Builtin(bp)) => bp.doc(self.db).clone(),
                    _ => String::new(),
                };
                (name.clone(), doc)
            })
            .collect()
    }

    pub fn parse(&self, file: File) -> Parse {
        parse(self.db, file)
    }

    pub fn callable_for_def(&self, file: File, node: ast::DefStmt) -> Option<Callable> {
        let ptr = AstPtr::new(&ast::Statement::cast(node.syntax().clone())?);
        let stmt = source_map(self.db, file).stmt_map.get(&ptr)?;
        match &module(self.db, file)[*stmt] {
            Stmt::Def { func, .. } => Some(FunctionDef::Def { func: *func }.into()),
            _ => None,
        }
    }

    pub fn resolve_path_type(&self, file: File, node: &ast::PathType) -> Option<Type> {
        let usage = node
            .syntax()
            .ancestors()
            .find_map(ast::TypeComment::cast)
            .and_then(|type_comment| {
                let parent = type_comment.syntax().parent()?;
                let ptr = if ast::Suite::can_cast(parent.kind()) {
                    let grandparent = parent.parent()?;
                    if ast::DefStmt::can_cast(grandparent.kind()) {
                        AstPtr::new(&ast::Statement::cast(grandparent)?)
                    } else {
                        return None;
                    }
                } else {
                    let assign_stmt = type_comment
                        .syntax()
                        .siblings_with_tokens(ast::Direction::Prev)
                        .take_while(|el| !matches!(el.kind(), T!['\n'] | T![;]))
                        .filter_map(pesto_syntax::SyntaxElement::into_node)
                        .find_map(ast::AssignStmt::cast)?;
                    AstPtr::new(&ast::Statement::Assign(assign_stmt))
                };

                let stmt = source_map(self.db, file).stmt_map.get(&ptr)?;
                Some(InFile { file, value: *stmt })
            })
            .or_else(|| {
                let ptr = node.syntax().ancestors().find_map(|ancestor| {
                    if let Some(def_stmt) = ast::DefStmt::cast(ancestor.clone()) {
                        Some(AstPtr::new(&ast::Statement::Def(def_stmt)))
                    } else {
                        ast::AssignStmt::cast(ancestor)
                            .map(|assign_stmt| AstPtr::new(&ast::Statement::Assign(assign_stmt)))
                    }
                })?;
                let stmt = source_map(self.db, file).stmt_map.get(&ptr)?;
                Some(InFile { file, value: *stmt })
            });
        let segments = node
            .segments()
            .filter_map(|segment| segment.value())
            .map(|token| Name::from_str(token.text()))
            .collect::<SmallVec<_>>();
        Some(
            with_tcx(self.db, |tcx| {
                // TODO(withered-magic): The clone here is a bit ugly but should be fine.
                resolve_type_ref(tcx, &TypeRef::Path(segments.clone(), None), usage).0
            })
            .into(),
        )
    }

    pub fn resolve_call_expr(&self, file: File, expr: &ast::CallExpr) -> Option<Callable> {
        let ty = self.type_of_expr(file, &expr.callee()?)?;
        Some(match ty.ty.kind() {
            TyKind::Function(def) => def.clone().into(),
            TyKind::IntrinsicFunction(func, subst) => {
                Callable(CallableInner::IntrinsicFunction(*func, Some(subst.clone())))
            }
            TyKind::BuiltinFunction(func) => (*func).into(),
            TyKind::Rule(rule) => Callable(CallableInner::Rule(rule.clone())),
            TyKind::Provider(provider) => Callable(CallableInner::Provider(provider.clone())),
            TyKind::ProviderRawConstructor(name, provider) => Callable(
                CallableInner::ProviderRawConstructor(name.clone(), provider.clone()),
            ),
            TyKind::Tag(tag_class) => Callable(CallableInner::Tag(Arc::clone(tag_class))),
            TyKind::Macro(makro) => Callable(CallableInner::Macro(makro.clone())),
            TyKind::Subrule(subrule) => Callable(CallableInner::Subrule(Arc::clone(subrule))),
            _ => return None,
        })
    }

    pub fn resolve_def_stmt(&self, file: File, def_stmt: &ast::DefStmt) -> Option<Callable> {
        let module = module(self.db, file);
        let stmt = source_map(self.db, file)
            .stmt_map
            .get(&AstPtr::new(&ast::Statement::Def(def_stmt.clone())))?;
        let Stmt::Def { func, .. } = module[*stmt] else {
            return None;
        };
        Some(Callable(CallableInner::HirDef(FunctionDef::Def { func })))
    }

    pub fn type_of_expr(&self, file: File, expr: &ast::Expression) -> Option<Type> {
        let ptr = AstPtr::new(expr);
        let expr = source_map(self.db, file).expr_map.get(&ptr)?;
        Some(with_tcx(self.db, |tcx| tcx.infer_expr(file, *expr).into()))
    }

    /// Resolve expressions in input order. Release the writer between batches
    /// and keep a slot for missing expressions so callers can zip the results.
    pub fn types_of_exprs<'expr>(
        &self,
        file: File,
        expressions: impl Iterator<Item = &'expr ast::Expression>,
    ) -> Vec<Option<Type>> {
        const BATCH_SIZE: usize = 64;
        let map = &source_map(self.db, file).expr_map;
        let ids: SmallVec<[Option<ExprId>; BATCH_SIZE]> = expressions
            .map(|expr| map.get(&AstPtr::new(expr)).copied())
            .collect();
        let mut result = Vec::with_capacity(ids.len());
        for batch in ids.chunks(BATCH_SIZE) {
            let types: SmallVec<[Option<Type>; BATCH_SIZE]> = with_tcx(self.db, |tcx| {
                batch
                    .iter()
                    .map(|id| id.map(|id| tcx.infer_expr(file, id).into()))
                    .collect()
            });
            result.extend(types);
        }
        result
    }

    pub fn resolve_param(&self, file: File, param: &ast::Parameter) -> Option<(Param, Type)> {
        let module = module(self.db, file);
        let param = source_map(self.db, file)
            .param_map
            .get(&AstPtr::new(param))?;
        let (func, index) = module
            .param_to_def_stmt
            .get(param)
            .and_then(|(stmt, index)| match module[*stmt] {
                Stmt::Def { func, .. } => Some((func, index)),
                _ => None,
            })?;
        Some((
            Param(ParamInner::Param {
                func,
                index: *index,
            }),
            with_tcx(self.db, |tcx| tcx.infer_param(file, *param)).into(),
        ))
    }

    pub fn resolve_load_stmt(&self, file: File, load_stmt: &ast::LoadStmt) -> Option<File> {
        let ptr = AstPtr::new(&ast::Statement::Load(load_stmt.clone()));
        let stmt = source_map(self.db, file).stmt_map.get(&ptr)?;
        let Stmt::Load { load_stmt, .. } = module(self.db, file)[*stmt] else {
            return None;
        };
        with_tcx(self.db, |tcx| tcx.resolve_load_stmt(file, load_stmt))
    }

    pub fn resolve_load_item(&self, file: File, load_item: &ast::LoadItem) -> Option<LoadItem> {
        let ptr = AstPtr::new(load_item);
        let load_item = source_map(self.db, file).load_item_map.get(&ptr)?;
        Some(LoadItem {
            id: InFile {
                file,
                value: *load_item,
            },
        })
    }

    pub fn scope_for_module(&self, file: File) -> SemanticsScope<'_> {
        let resolver = Resolver::new_for_module(self.db, file);
        SemanticsScope { resolver }
    }

    pub fn scope_for_expr(&self, file: File, expr: &ast::Expression) -> Option<SemanticsScope<'_>> {
        let ptr = AstPtr::new(expr);
        let expr = source_map(self.db, file).expr_map.get(&ptr)?;
        let resolver = Resolver::new_for_expr(self.db, file, *expr);
        Some(SemanticsScope { resolver })
    }

    pub fn scope_for_offset(&self, file: File, offset: TextSize) -> SemanticsScope<'_> {
        let resolver = Resolver::new_for_offset(self.db, file, offset);
        SemanticsScope { resolver }
    }

    pub fn resolve_call_expr_active_param(
        &self,
        file: File,
        expr: &ast::CallExpr,
        active_arg: usize,
    ) -> Option<usize> {
        let ptr = AstPtr::new(&ast::Expression::Call(expr.clone()));
        let expr = source_map(self.db, file).expr_map.get(&ptr)?;
        with_tcx(self.db, |tcx| {
            tcx.resolve_call_expr_active_param(file, *expr, active_arg)
        })
    }

    pub fn def_for_load_item(&self, load_item: &LoadItem) -> Option<ScopeDef> {
        let load_stmt = load_item.load_stmt(self.db)?;
        let loaded_file = self.resolve_load_stmt(load_item.id.file, &load_stmt)?;
        self.scope_for_module(loaded_file)
            .resolve_name(&load_item.name(self.db))
            .into_iter()
            .next()
    }
}

pub struct SemanticsScope<'a> {
    resolver: Resolver<'a>,
}

impl SemanticsScope<'_> {
    pub fn names(&self) -> impl Iterator<Item = (Name, ScopeDef)> {
        self.resolver
            .names()
            .into_iter()
            .map(|(name, def)| (name, def.into()))
    }

    pub fn exports(&self) -> impl Iterator<Item = (Name, ScopeDef)> {
        self.resolver
            .module_defs(true)
            .into_iter()
            .map(|(name, def)| (name, def.into()))
    }

    pub fn resolve_name(&self, name: &Name) -> Vec<ScopeDef> {
        let mut defs: Vec<ScopeDef> = match self.resolver.resolve_name(name) {
            Some((_, defs)) => defs.map(|def| def.def.clone().into()).collect(),
            None => Vec::new(),
        };
        if defs.is_empty()
            && let Some(def) = self.resolver.resolve_name_in_prelude_or_builtins(name)
        {
            defs.push(def.into());
        }
        defs
    }
}

/// A type. Mostly serves as a public API for [`typeck::Ty`].
#[derive(Clone, Debug)]
pub struct Type {
    pub(crate) ty: Ty,
}

impl Type {
    pub fn is_function(&self) -> bool {
        matches!(
            self.ty.kind(),
            TyKind::Function(_) | TyKind::BuiltinFunction(_) | TyKind::IntrinsicFunction(_, _)
        )
    }

    pub fn is_callable(&self) -> bool {
        self.is_function()
            || matches!(
                self.ty.kind(),
                TyKind::Rule(_)
                    | TyKind::Provider(_)
                    | TyKind::ProviderRawConstructor(_, _)
                    | TyKind::Tag(_)
                    | TyKind::Macro(_)
                    | TyKind::Subrule(_)
            )
    }

    pub fn is_unknown(&self) -> bool {
        self.ty.kind() == &TyKind::Unknown
    }

    pub fn is_user_defined_function(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Function(_))
    }

    pub fn params(&self, db: &dyn Db) -> Vec<(Param, Self)> {
        match self.ty.params(db) {
            Some(params) => params.map(|(param, ty)| (param, ty.into())).collect(),
            None => Vec::new(),
        }
    }

    pub fn doc(&self, db: &dyn Db) -> Option<String> {
        match self.ty.kind() {
            TyKind::BuiltinFunction(func) => Some(func.doc(db).clone()),
            TyKind::BuiltinType(ty, _) => Some(ty.doc(db).clone()),
            TyKind::Depset(_) => builtin_types(db)
                .types(db)
                .get("depset")
                .and_then(|ty| match ty.kind() {
                    TyKind::BuiltinType(bt, _) => Some(bt.doc(db).clone()),
                    _ => None,
                }),
            TyKind::Function(def) => def.func().doc(db).map(str::to_owned),
            TyKind::IntrinsicFunction(func, _) => Some(func.doc(db).clone()),
            TyKind::Rule(rule) => rule.doc.as_ref().map(Box::to_string),
            TyKind::Provider(provider) | TyKind::ProviderInstance(provider) => provider.doc(db),
            TyKind::ModuleExtension(module_extension)
            | TyKind::ModuleExtensionProxy(module_extension) => {
                module_extension.doc.as_ref().map(Box::to_string)
            }
            TyKind::Target => Some(TARGET_DOC.into()),
            TyKind::Macro(makro) => makro.doc.map(|doc| doc.value(db).to_string()),
            _ => None,
        }
    }

    pub fn fields(&self, db: &dyn Db) -> Vec<(Field, Self)> {
        let Some(fields) = self.ty.fields(db) else {
            return Vec::new();
        };

        fields.map(|(name, ty)| (name, ty.into())).collect()
    }

    pub fn provider_fields_source(&self, db: &dyn Db) -> Option<InFile<ast::DictExpr>> {
        match self.ty.kind() {
            TyKind::Provider(provider) | TyKind::ProviderInstance(provider) => {
                let dict_expr = match provider {
                    Provider::Builtin(_) => return None,
                    Provider::Custom(provider) => {
                        provider.fields.as_ref().and_then(|fields| fields.expr)?
                    }
                };
                source_map(db, dict_expr.file)
                    .expr_map_back
                    .get(&dict_expr.value)
                    .and_then(|ptr| ptr.clone().cast::<ast::DictExpr>())
                    .and_then(|ptr| {
                        Some(InFile {
                            file: dict_expr.file,
                            value: ptr.try_to_node(&parse(db, dict_expr.file).syntax(db))?,
                        })
                    })
            }
            _ => None,
        }
    }

    pub fn is_module_extension(&self) -> bool {
        matches!(self.ty.kind(), TyKind::ModuleExtension(_))
    }

    pub fn is_module_extension_proxy(&self) -> bool {
        matches!(self.ty.kind(), TyKind::ModuleExtensionProxy(_))
    }

    pub fn is_repository_rule(&self) -> bool {
        matches!(
            self.ty.kind(),
            TyKind::Rule(Rule {
                kind: RuleKind::Repository,
                ..
            })
        )
    }

    pub fn module_extension_tags_source(&self, db: &dyn Db) -> Option<InFile<ast::DictExpr>> {
        let dict_expr = match self.ty.kind() {
            TyKind::ModuleExtension(ext) | TyKind::ModuleExtensionProxy(ext) => {
                ext.tag_classes_expr?
            }
            _ => return None,
        };
        source_map(db, dict_expr.file)
            .expr_map_back
            .get(&dict_expr.value)
            .and_then(|ptr| ptr.clone().cast::<ast::DictExpr>())
            .and_then(|ptr| {
                Some(InFile {
                    file: dict_expr.file,
                    value: ptr.try_to_node(&parse(db, dict_expr.file).syntax(db))?,
                })
            })
    }

    pub fn known_keys(&self, db: &dyn Db) -> Option<Vec<String>> {
        self.ty.known_keys().map(|known_keys| {
            known_keys
                .iter()
                .map(|(name, _)| name.value(db).to_string())
                .collect()
        })
    }

    pub fn known_keys_with_tys(&self, db: &dyn Db) -> Option<Vec<(String, Self)>> {
        self.ty.known_keys().map(|known_keys| {
            known_keys
                .iter()
                .map(|(name, ty)| (name.value(db).to_string(), ty.widen().into()))
                .collect()
        })
    }

    pub fn forwarded_kwargs_params(&self, db: &dyn Db) -> Vec<(Param, Self)> {
        match self.ty.kind() {
            TyKind::Function(def) => with_tcx(db, |tcx| {
                tcx.forwarded_kwargs_params(def)
                    .into_iter()
                    .map(|(p, t)| (p, t.into()))
                    .collect()
            }),
            _ => Vec::new(),
        }
    }

    pub fn dict_value_ty(&self) -> Option<Self> {
        match self.ty.kind() {
            TyKind::Dict(_, value_ty, _) => Some(value_ty.clone().into()),
            _ => None,
        }
    }

    pub fn variable_tuple_element_ty(&self) -> Option<Self> {
        match self.ty.kind() {
            TyKind::Tuple(Tuple::Variable(ty)) => Some(ty.clone().into()),
            _ => None,
        }
    }

    pub fn is_subrule(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Subrule(_))
    }

    pub fn is_unknown_or_any(&self) -> bool {
        matches!(
            self.ty.kind(),
            TyKind::Unknown | TyKind::Any | TyKind::Unbound
        )
    }

    pub fn is_macro_or_rule(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Rule(_) | TyKind::Macro(_))
    }

    pub fn is_rule(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Rule(_))
    }

    pub fn is_macro(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Macro(_))
    }

    pub fn is_tag(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Tag(_))
    }

    pub fn is_aspect(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Aspect(_))
    }

    pub fn is_provider(&self) -> bool {
        matches!(
            self.ty.kind(),
            TyKind::Provider(_) | TyKind::ProviderInstance(_)
        )
    }

    pub fn is_provider_constructor(&self) -> bool {
        matches!(self.ty.kind(), TyKind::Provider(_))
    }

    pub fn bazel_doc_url(&self, db: &dyn Db) -> Option<String> {
        match self.ty.kind() {
            TyKind::BuiltinType(bt, _) => {
                let name = bt.name(db);
                let section = match name.as_str() {
                    "attr" | "native" => "toplevel",
                    _ => "builtins",
                };
                Some(format!("https://bazel.build/rules/lib/{section}/{name}"))
            }
            TyKind::Depset(_) => Some("https://bazel.build/rules/lib/builtins/depset".to_string()),
            TyKind::Target => Some("https://bazel.build/rules/lib/builtins/Target".to_string()),
            TyKind::Provider(Provider::Builtin(bp))
            | TyKind::ProviderInstance(Provider::Builtin(bp)) => Some(format!(
                "https://bazel.build/rules/lib/providers/{}",
                bp.name(db)
            )),
            TyKind::BuiltinFunction(func) => {
                let name = func.name(db);
                if let Some(parent) = func.parent_type(db) {
                    let section = match parent.as_str() {
                        "attr" | "native" => "toplevel",
                        _ => "builtins",
                    };
                    Some(format!(
                        "https://bazel.build/rules/lib/{section}/{parent}#{name}"
                    ))
                } else {
                    Some(format!("https://bazel.build/rules/lib/globals/bzl#{name}"))
                }
            }
            _ => None,
        }
    }

    pub fn is_builtin_namespace(&self) -> bool {
        matches!(self.ty.kind(), TyKind::BuiltinType(_, _))
    }

    pub fn rule_attrs_source(&self, db: &dyn Db) -> Option<InFile<ast::DictExpr>> {
        let attrs_expr = match self.ty.kind() {
            TyKind::Struct(Some(
                typeck::Struct::RuleAttributes { attrs, .. }
                | typeck::Struct::TransitionAttributes(attrs),
            )) => attrs.expr?,
            _ => return None,
        };
        source_map(db, attrs_expr.file)
            .expr_map_back
            .get(&attrs_expr.value)
            .and_then(|ptr| ptr.clone().cast::<ast::DictExpr>())
            .and_then(|ptr| {
                Some(InFile {
                    file: attrs_expr.file,
                    value: ptr.try_to_node(&parse(db, attrs_expr.file).syntax(db))?,
                })
            })
    }

    pub fn rule_attr_source(&self, _db: &dyn Db, attr_name: &str) -> Option<InFile<SyntaxNodePtr>> {
        let TyKind::Struct(Some(
            typeck::Struct::RuleAttributes { attrs, .. }
            | typeck::Struct::TransitionAttributes(attrs),
        )) = self.ty.kind()
        else {
            return None;
        };
        attrs
            .attrs
            .iter()
            .find_map(|(name, attr)| (name.as_str() == attr_name).then(|| attr.as_ref()?.source)?)
    }

    pub fn ctx_rule_attr_source(
        &self,
        _db: &dyn Db,
        attr_name: &str,
    ) -> Option<InFile<SyntaxNodePtr>> {
        let TyKind::BuiltinType(_, Some(typeck::TyData::Attributes(_, attrs))) = self.ty.kind()
        else {
            return None;
        };
        attrs
            .attrs
            .iter()
            .find_map(|(name, attr)| (name.as_str() == attr_name).then(|| attr.as_ref()?.source)?)
    }

    pub fn builtin_type_target(&self, db: &dyn Db) -> Option<BuiltinTarget> {
        match self.ty.kind() {
            TyKind::BuiltinType(bt, _) => Some(BuiltinTarget::Type {
                name: bt.name(db).as_str().to_string(),
                member: None,
                param: None,
            }),
            TyKind::Provider(Provider::Builtin(bp))
            | TyKind::ProviderInstance(Provider::Builtin(bp))
            | TyKind::ProviderRawConstructor(_, Provider::Builtin(bp)) => {
                Some(BuiltinTarget::Provider {
                    name: bp.name(db).as_str().to_string(),
                    field: None,
                    param: None,
                })
            }
            TyKind::Target => Some(BuiltinTarget::Type {
                name: "Target".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Depset(_) => Some(BuiltinTarget::Type {
                name: "depset".to_string(),
                member: None,
                param: None,
            }),
            TyKind::String(_) | TyKind::StringElems => Some(BuiltinTarget::Type {
                name: "string".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Bytes | TyKind::BytesElems => Some(BuiltinTarget::Type {
                name: "bytes".to_string(),
                member: None,
                param: None,
            }),
            TyKind::List(_) => Some(BuiltinTarget::Type {
                name: "list".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Dict(_, _, _) => Some(BuiltinTarget::Type {
                name: "dict".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Struct(_) => Some(BuiltinTarget::Type {
                name: "struct".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Attribute(_) => Some(BuiltinTarget::Type {
                name: "Attribute".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Bool(_) => Some(BuiltinTarget::Type {
                name: "bool".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Int(_) => Some(BuiltinTarget::Type {
                name: "int".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Float => Some(BuiltinTarget::Type {
                name: "float".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Range => Some(BuiltinTarget::Type {
                name: "range".to_string(),
                member: None,
                param: None,
            }),
            TyKind::Tuple(_) => Some(BuiltinTarget::Type {
                name: "tuple".to_string(),
                member: None,
                param: None,
            }),
            TyKind::BuiltinFunction(func) => {
                if let Some(parent) = func.parent_type(db) {
                    Some(BuiltinTarget::Type {
                        name: parent.clone(),
                        member: Some(func.name(db).as_str().to_string()),
                        param: None,
                    })
                } else {
                    Some(BuiltinTarget::GlobalFunction {
                        context: BuiltinGlobalContext::Bzl,
                        name: func.name(db).as_str().to_string(),
                        param: None,
                    })
                }
            }
            TyKind::IntrinsicFunction(func, _) => {
                if let Some(parent) = find_intrinsic_method_parent(db, *func) {
                    Some(BuiltinTarget::Type {
                        name: parent.to_string(),
                        member: Some(func.name(db).as_str().to_string()),
                        param: None,
                    })
                } else {
                    Some(BuiltinTarget::IntrinsicFunction {
                        name: func.name(db).as_str().to_string(),
                        param: None,
                    })
                }
            }
            TyKind::Union(tys) => tys
                .iter()
                .filter(|t| !matches!(t.kind(), TyKind::None))
                .find_map(|t| Self { ty: t.clone() }.builtin_type_target(db)),
            _ => None,
        }
    }

    pub fn builtin_member_target(&self, db: &dyn Db, member_name: &str) -> Option<BuiltinTarget> {
        match self.ty.kind() {
            TyKind::BuiltinType(bt, _) => {
                let has_member = bt.fields(db).iter().any(|f| f.name.as_str() == member_name)
                    || bt
                        .methods(db)
                        .iter()
                        .any(|m| m.name(db).as_str() == member_name);
                has_member.then(|| BuiltinTarget::Type {
                    name: bt.name(db).as_str().to_string(),
                    member: Some(member_name.to_string()),
                    param: None,
                })
            }
            TyKind::ProviderInstance(Provider::Builtin(bp)) => bp
                .fields(db)
                .iter()
                .any(|f| f.name.as_str() == member_name)
                .then(|| BuiltinTarget::Provider {
                    name: bp.name(db).as_str().to_string(),
                    field: Some(member_name.to_string()),
                    param: None,
                }),
            TyKind::Target => self
                .fields(db)
                .iter()
                .any(|(f, _)| f.name(db).as_str() == member_name)
                .then(|| BuiltinTarget::Type {
                    name: "Target".to_string(),
                    member: Some(member_name.to_string()),
                    param: None,
                }),
            TyKind::Depset(_)
            | TyKind::String(_)
            | TyKind::Bytes
            | TyKind::List(_)
            | TyKind::Dict(_, _, _) => {
                let type_name = match self.ty.kind() {
                    TyKind::Depset(_) => "depset",
                    TyKind::String(_) => "string",
                    TyKind::Bytes => "bytes",
                    TyKind::List(_) => "list",
                    TyKind::Dict(_, _, _) => "dict",
                    _ => unreachable!(),
                };
                let class = intrinsic_class_for_name(db, type_name)?;
                class
                    .fields(db)
                    .iter()
                    .any(|f| f.name.as_str() == member_name)
                    .then(|| BuiltinTarget::Type {
                        name: type_name.to_string(),
                        member: Some(member_name.to_string()),
                        param: None,
                    })
            }
            TyKind::Struct(Some(typeck::Struct::RuleAttributes { rule_kind, .. })) => {
                let common = common_attributes_query(db);
                let is_repository = matches!(rule_kind, RuleKind::Repository);
                let attrs = if is_repository {
                    common.repository(db)
                } else {
                    common.build(db)
                };
                attrs
                    .iter()
                    .any(|(n, _)| n.as_str() == member_name)
                    .then(|| BuiltinTarget::CommonRuleAttribute {
                        is_repository,
                        name: member_name.to_string(),
                    })
            }
            TyKind::Union(tys) => tys
                .iter()
                .filter(|t| !matches!(t.kind(), TyKind::None))
                .find_map(|t| Self { ty: t.clone() }.builtin_member_target(db, member_name)),
            _ => None,
        }
    }

    pub fn definition_source(&self, db: &dyn Db) -> Option<InFile<SyntaxNodePtr>> {
        match self.ty.kind() {
            TyKind::Provider(Provider::Custom(provider))
            | TyKind::ProviderInstance(Provider::Custom(provider))
            | TyKind::ProviderRawConstructor(_, Provider::Custom(provider)) => {
                let expr = provider.fields.as_ref()?.expr?;
                let ptr = source_map(db, expr.file)
                    .expr_map_back
                    .get(&expr.value)?
                    .syntax_node_ptr();
                Some(InFile {
                    file: expr.file,
                    value: ptr,
                })
            }
            TyKind::Rule(rule) => {
                let expr = rule.attrs.as_ref()?.expr?;
                let ptr = source_map(db, expr.file)
                    .expr_map_back
                    .get(&expr.value)?
                    .syntax_node_ptr();
                Some(InFile {
                    file: expr.file,
                    value: ptr,
                })
            }
            TyKind::Macro(makro) => {
                let expr = makro.attrs.as_ref()?.expr?;
                let ptr = source_map(db, expr.file)
                    .expr_map_back
                    .get(&expr.value)?
                    .syntax_node_ptr();
                Some(InFile {
                    file: expr.file,
                    value: ptr,
                })
            }
            TyKind::Subrule(subrule) => subrule.implementation.as_ref()?.stmt(db).map(|stmt| {
                let ptr = source_map(db, stmt.file)
                    .stmt_map_back
                    .get(&stmt.value)
                    .expect("expected stmt ptr")
                    .syntax_node_ptr();
                InFile {
                    file: stmt.file,
                    value: ptr,
                }
            }),
            TyKind::Struct(Some(typeck::Struct::Inline { call_expr, .. })) => {
                let ptr = source_map(db, call_expr.file)
                    .expr_map_back
                    .get(&call_expr.value)?
                    .syntax_node_ptr();
                Some(InFile {
                    file: call_expr.file,
                    value: ptr,
                })
            }
            _ => None,
        }
    }

    pub fn try_as_inline_struct(&self) -> Option<Struct> {
        match self.ty.kind() {
            TyKind::Struct(strukt) => strukt.as_ref().and_then(|strukt| match strukt {
                typeck::Struct::Inline { call_expr, .. } => Some(Struct {
                    call_expr: *call_expr,
                }),
                _ => None,
            }),
            _ => None,
        }
    }
}

impl From<Ty> for Type {
    fn from(ty: Ty) -> Self {
        Self { ty }
    }
}

/// A Bazel struct, created with the `struct()` function.
#[derive(Clone, Debug)]
pub struct Struct {
    /// The `struct()` call that created this struct.
    call_expr: InFile<ExprId>,
}

impl Struct {
    /// Returns the AST node corresponding to the `struct()` call that created this struct.
    pub fn call_expr(&self, db: &dyn Db) -> Option<InFile<ast::CallExpr>> {
        let call_expr = source_map(db, self.call_expr.file)
            .expr_map_back
            .get(&self.call_expr.value)
            .cloned()?
            .cast::<ast::CallExpr>()?
            .try_to_node(&parse(db, self.call_expr.file).syntax(db))?;
        Some(InFile {
            file: self.call_expr.file,
            value: call_expr,
        })
    }
}

/// A variable definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variable {
    expr: Option<InFile<ExprId>>,
}

impl Variable {
    /// Whether the variable is user-defined; `false` in the case of
    /// variables from e.g. Bazel builtins.
    pub fn is_user_defined(&self) -> bool {
        self.expr.is_some()
    }
}

/// A callable value, e.g. a function, rule, etc.
/// The actual data is stored in [`CallableInner`], which wraps some
/// crate-internal data types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Callable(CallableInner);

impl Callable {
    pub fn name(&self, db: &dyn Db) -> Name {
        match &self.0 {
            CallableInner::HirDef(def) => def.func().name(db),
            CallableInner::IntrinsicFunction(func, _) => func.name(db),
            CallableInner::BuiltinFunction(func) => func.name(db),
            CallableInner::Rule(_) => Name::new_inline("rule"),
            CallableInner::Provider(provider) => provider
                .name(db)
                .cloned()
                .unwrap_or_else(|| Name::new_inline("provider")),
            CallableInner::ProviderRawConstructor(name, _) => name.clone(),
            CallableInner::Tag(_) => Name::new_inline("tag"),
            CallableInner::Macro(_) => Name::new_inline("macro"),
            CallableInner::Subrule(_) => Name::new_inline("subrule"),
        }
    }

    pub fn params(&self, db: &dyn Db) -> Vec<(Param, Type)> {
        self.ty(db).params(db)
    }

    pub fn forwarded_kwargs_params(&self, db: &dyn Db) -> Vec<(Param, Type)> {
        self.ty(db).forwarded_kwargs_params(db)
    }

    pub fn forwarded_rule_attrs_sources(&self, db: &dyn Db) -> Vec<InFile<ast::DictExpr>> {
        match &self.0 {
            CallableInner::HirDef(def) => with_tcx(db, |tcx| tcx.forwarded_rule_attrs_sources(def)),
            _ => Vec::new(),
        }
    }

    pub fn ty(&self, db: &dyn Db) -> Type {
        match &self.0 {
            CallableInner::HirDef(def) => TyKind::Function(def.clone()).intern(),
            CallableInner::IntrinsicFunction(func, subst) => TyKind::IntrinsicFunction(
                *func,
                subst
                    .clone()
                    .unwrap_or_else(|| Substitution::new_identity(func.num_vars(db))),
            )
            .intern(),
            CallableInner::BuiltinFunction(func) => TyKind::BuiltinFunction(*func).intern(),
            CallableInner::Rule(rule) => TyKind::Rule(rule.clone()).intern(),
            CallableInner::Provider(provider) => TyKind::Provider(provider.clone()).intern(),
            CallableInner::ProviderRawConstructor(name, provider) => {
                TyKind::ProviderRawConstructor(name.clone(), provider.clone()).intern()
            }
            CallableInner::Tag(tag_class) => TyKind::Tag(Arc::clone(tag_class)).intern(),
            CallableInner::Macro(makro) => TyKind::Macro(makro.clone()).intern(),
            CallableInner::Subrule(subrule) => TyKind::Subrule(Arc::clone(subrule)).intern(),
        }
        .into()
    }

    pub fn ret_ty(&self, db: &dyn Db) -> Type {
        self.ty(db)
            .ty
            .ret_ty(db)
            .expect("expected return type")
            .into()
    }

    pub fn doc(&self, db: &dyn Db) -> Option<String> {
        match &self.0 {
            CallableInner::HirDef(def) => def.func().doc(db).map(str::to_owned),
            CallableInner::BuiltinFunction(func) => Some(func.doc(db).clone()),
            CallableInner::IntrinsicFunction(func, _) => Some(func.doc(db).clone()),
            CallableInner::Rule(rule) => rule.doc.as_ref().map(Box::to_string),
            CallableInner::Provider(provider)
            | CallableInner::ProviderRawConstructor(_, provider) => match provider {
                Provider::Builtin(provider) => Some(provider.doc(db).clone()),
                Provider::Custom(provider) => provider.doc.map(|doc| doc.value(db).to_string()),
            },
            CallableInner::Tag(tag_class) => {
                tag_class.doc.as_ref().map(|doc| doc.value(db).to_string())
            }
            CallableInner::Macro(makro) => makro.doc.as_ref().map(|doc| doc.value(db).to_string()),
            CallableInner::Subrule(subrule) => {
                subrule.doc.as_ref().map(|doc| doc.value(db).to_string())
            }
        }
    }

    pub fn file(&self) -> Option<File> {
        match &self.0 {
            CallableInner::HirDef(def) => def.def_file(),
            _ => None,
        }
    }

    pub fn is_user_defined(&self) -> bool {
        matches!(self.0, CallableInner::HirDef(_))
    }

    fn attribute_kind(&self, db: &dyn Db, name: &str) -> Option<typeck::AttributeKind> {
        let (_, attr) = match &self.0 {
            CallableInner::Rule(rule) => rule.attrs(db).find(|(n, _)| n.as_str() == name)?,
            CallableInner::Macro(mac) => mac.attrs().find(|(n, _)| n.as_str() == name)?,
            _ => return None,
        };
        Some(attr.kind.clone())
    }

    /// Whether a rule or symbolic macro declares this argument as a label
    /// or list of labels. Other callables do not expose an attribute schema.
    pub fn is_label_attribute(&self, db: &dyn Db, name: &str) -> Option<bool> {
        use typeck::AttributeKind;
        Some(matches!(
            self.attribute_kind(db, name)?,
            AttributeKind::Label
                | AttributeKind::LabelList
                | AttributeKind::DormantLabel
                | AttributeKind::DormantLabelList
        ))
    }

    /// Only one side of a label/string dictionary denotes a dependency.
    pub fn is_label_dict_entry(&self, db: &dyn Db, name: &str, key: bool) -> bool {
        use typeck::AttributeKind;
        matches!(
            (self.attribute_kind(db, name), key),
            (Some(AttributeKind::LabelKeyedStringDict), true)
                | (Some(AttributeKind::StringKeyedLabelDict), false)
        )
    }

    pub fn is_rule(&self) -> bool {
        matches!(self.0, CallableInner::Rule(_))
    }

    pub fn is_tag(&self) -> bool {
        matches!(self.0, CallableInner::Tag(_))
    }

    pub fn is_macro(&self) -> bool {
        matches!(self.0, CallableInner::Macro(_))
    }

    pub fn provider_fields_source(&self, db: &dyn Db) -> Option<InFile<ast::DictExpr>> {
        let fields_expr = match &self.0 {
            CallableInner::Provider(Provider::Custom(provider))
            | CallableInner::ProviderRawConstructor(_, Provider::Custom(provider)) => {
                provider.fields.as_ref()?.expr?
            }
            _ => return None,
        };
        source_map(db, fields_expr.file)
            .expr_map_back
            .get(&fields_expr.value)
            .and_then(|ptr| ptr.clone().cast::<ast::DictExpr>())
            .and_then(|ptr| {
                Some(InFile {
                    file: fields_expr.file,
                    value: ptr.try_to_node(&parse(db, fields_expr.file).syntax(db))?,
                })
            })
    }

    pub fn rule_attrs_source(&self, db: &dyn Db) -> Option<InFile<ast::DictExpr>> {
        let attrs_expr = match &self.0 {
            CallableInner::Rule(rule) => rule.attrs.as_ref()?.expr?,
            CallableInner::Macro(makro) => makro.attrs.as_ref()?.expr?,
            CallableInner::Tag(tag) => tag.attrs_expr?,
            _ => return None,
        };

        source_map(db, attrs_expr.file)
            .expr_map_back
            .get(&attrs_expr.value)
            .and_then(|ptr| ptr.clone().cast::<ast::DictExpr>())
            .and_then(|ptr| {
                Some(InFile {
                    file: attrs_expr.file,
                    value: ptr.try_to_node(&parse(db, attrs_expr.file).syntax(db))?,
                })
            })
    }
}

impl From<FunctionDef> for Callable {
    fn from(def: FunctionDef) -> Self {
        Self(CallableInner::HirDef(def))
    }
}

impl From<BuiltinFunction> for Callable {
    fn from(func: BuiltinFunction) -> Self {
        Self(CallableInner::BuiltinFunction(func))
    }
}

/// Reperesents different types of callables.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CallableInner {
    /// A user-defined function.
    HirDef(FunctionDef),

    // An intrinsic function, i.e. a function defined by the Starlark spec.
    IntrinsicFunction(IntrinsicFunction, Option<Substitution>),

    /// A builtin function (e.g. Bazel builtins).
    BuiltinFunction(BuiltinFunction),

    /// A Bazel rule.
    Rule(Rule),

    /// A Bazel provider.
    Provider(Provider),

    /// The raw constructor for a Bazel provider.
    /// See: <https://bazel.build/rules/lib/globals/bzl.html#provider>
    ProviderRawConstructor(Name, Provider),

    /// A Bazel tag.
    Tag(Arc<TagClass>),

    /// A Bazel symbolic macro.
    Macro(Macro),

    /// A Bazel subrule.
    Subrule(Arc<Subrule>),
}

/// A parameter for a function, rule, etc.
/// The actual data is stored in [`ParamInner`], which wraps some
/// crate-internal data types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param(pub(crate) ParamInner);

impl Param {
    pub fn builtin_target(&self, db: &dyn Db, file: File) -> Option<BuiltinTarget> {
        match &self.0 {
            ParamInner::BuiltinParam { parent, index } => {
                let param_name = parent.params(db).get(*index)?.name().as_str().to_string();
                let func_name = parent.name(db).as_str().to_string();
                if let Some(parent_ty) = parent.parent_type(db) {
                    Some(BuiltinTarget::Type {
                        name: parent_ty.clone(),
                        member: Some(func_name),
                        param: Some(param_name),
                    })
                } else {
                    let context = resolve_global_context_for_file(db, file, &func_name, true);
                    Some(BuiltinTarget::GlobalFunction {
                        context,
                        name: func_name,
                        param: Some(param_name),
                    })
                }
            }
            ParamInner::IntrinsicParam { parent, index } => {
                let func_name = parent.name(db).as_str().to_string();
                let raw_params = parent.params(db);
                let param = raw_params.get(*index)?;
                let positional_count = raw_params
                    .iter()
                    .filter(|p| matches!(p, IntrinsicFunctionParam::Positional { .. }))
                    .count();
                let param_name = match param {
                    IntrinsicFunctionParam::Keyword { name, .. } => name.as_str().to_string(),
                    IntrinsicFunctionParam::Positional { .. } => {
                        if positional_count == 1 {
                            "x".to_string()
                        } else {
                            format!("x{index}")
                        }
                    }
                    IntrinsicFunctionParam::ArgsList { .. } => "args".to_string(),
                    IntrinsicFunctionParam::KwargsDict => "kwargs".to_string(),
                };
                if let Some(parent_ty) = find_intrinsic_method_parent(db, *parent) {
                    Some(BuiltinTarget::Type {
                        name: parent_ty.to_string(),
                        member: Some(func_name),
                        param: Some(param_name),
                    })
                } else {
                    Some(BuiltinTarget::IntrinsicFunction {
                        name: func_name,
                        param: Some(param_name),
                    })
                }
            }
            ParamInner::ProviderParam {
                provider: Provider::Builtin(bp),
                index,
            } => {
                let param_name = bp.params(db).get(*index)?.name().as_str().to_string();
                Some(BuiltinTarget::Provider {
                    name: bp.name(db).as_str().to_string(),
                    field: None,
                    param: Some(param_name),
                })
            }
            ParamInner::RuleParam(RuleParam::BuiltinKeyword(kind, index)) => {
                let name = common_attributes_query(db)
                    .get(db, kind.clone(), *index)
                    .0
                    .as_str()
                    .to_string();
                Some(BuiltinTarget::CommonRuleAttribute {
                    is_repository: matches!(kind, RuleKind::Repository),
                    name,
                })
            }
            ParamInner::RuleParam(RuleParam::Keyword { name, attr }) if attr.source.is_none() => {
                common_attributes_query(db)
                    .build(db)
                    .iter()
                    .any(|(n, _)| n == name)
                    .then(|| BuiltinTarget::CommonRuleAttribute {
                        is_repository: false,
                        name: name.as_str().to_string(),
                    })
            }
            _ => None,
        }
    }
}

/// Reperesents parameters for different types of callables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ParamInner {
    /// A function or lambda parameter.
    Param { func: Function, index: usize },

    /// A parameter for an intrinsic function (i.e. a Starlark builtin).
    IntrinsicParam {
        parent: IntrinsicFunction,
        index: usize,
    },

    /// A parameter for a builtin function (e.g. Bazel builtins).
    BuiltinParam {
        parent: BuiltinFunction,
        index: usize,
    },

    /// Corresponds to a rule attribute.
    RuleParam(RuleParam),

    /// Corresponds to a provider field.
    ProviderParam { provider: Provider, index: usize },

    /// Corresponds to a tag attribute.
    TagParam(TagParam),
}

/// An item in a load statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadItem {
    id: InFile<LoadItemId>,
}

impl LoadItem {
    /// Returns the AST node for the corresponding load statement.
    pub fn load_stmt(&self, db: &dyn Db) -> Option<ast::LoadStmt> {
        source_map(db, self.id.file)
            .load_item_map_back
            .get(&self.id.value)
            .and_then(|ptr| ptr.try_to_node(&parse(db, self.id.file).syntax(db)))
            .and_then(|node| node.syntax().parent())
            .and_then(ast::LoadStmt::cast)
    }

    /// The name of the item being loaded by the load statement.
    pub fn name(&self, db: &dyn Db) -> Name {
        match &module(db, self.id.file).load_items[self.id.value] {
            def::LoadItem::Direct { name, .. } | def::LoadItem::Aliased { name, .. } => {
                Name::from_str(name)
            }
        }
    }

    /// The module label string from the enclosing `load(...)` statement.
    pub fn module_label(&self, db: &dyn Db) -> Option<String> {
        let load_stmt = self.load_stmt(db)?;
        let tok = load_stmt.module()?.name()?;
        let s = ast::AstToken::cast(tok).and_then(|s: ast::String| s.value())?;
        Some(s.to_string())
    }
}

/// Represents the different types of definition present within a scope.
/// Mostly provides a nicer API for [`scope::ScopeDef`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScopeDef {
    /// A function definition.
    Callable(Callable),

    /// A variable definition.
    Variable(Variable),

    /// A parameter for a user-defined function.
    Parameter(Param),

    /// An item loaded by a `load` statement.
    LoadItem(LoadItem),
}

impl ScopeDef {
    pub fn syntax_node_ptr(&self, db: &dyn Db) -> Option<InFile<SyntaxNodePtr>> {
        match self {
            Self::Callable(Callable(CallableInner::HirDef(def))) => {
                Some(def.func().syntax_node_ptr(db))
            }
            Self::Variable(Variable { expr: Some(expr) }) => source_map(db, expr.file)
                .expr_map_back
                .get(&expr.value)
                .map(|ptr| InFile {
                    file: expr.file,
                    value: ptr.syntax_node_ptr(),
                }),
            Self::Parameter(param) => param.syntax_node_ptr(db),
            Self::LoadItem(LoadItem { id }) => source_map(db, id.file)
                .load_item_map_back
                .get(&id.value)
                .map(|ptr| InFile {
                    file: id.file,
                    value: ptr.syntax_node_ptr(),
                }),
            _ => None,
        }
    }

    pub fn ty(&self, db: &dyn Db) -> Type {
        match self {
            Self::Variable(Variable { expr: Some(expr) }) => {
                with_tcx(db, |tcx| tcx.infer_expr(expr.file, expr.value))
            }
            Self::Callable(callable) => return callable.ty(db),
            Self::LoadItem(LoadItem { id }) => {
                with_tcx(db, |tcx| tcx.infer_load_item(id.file, id.value))
            }
            _ => Ty::unknown(),
        }
        .into()
    }

    pub fn is_user_defined(&self) -> bool {
        match self {
            Self::Callable(it) => it.is_user_defined(),
            Self::Variable(it) => it.is_user_defined(),
            _ => true,
        }
    }

    pub fn builtin_target(&self, db: &dyn Db, file: File, name: &str) -> Option<BuiltinTarget> {
        match self {
            Self::Callable(Callable(CallableInner::BuiltinFunction(func))) => {
                let func_name = func.name(db).as_str().to_string();
                if let Some(parent) = func.parent_type(db) {
                    Some(BuiltinTarget::Type {
                        name: parent.clone(),
                        member: Some(func_name),
                        param: None,
                    })
                } else {
                    let context = resolve_global_context_for_file(db, file, &func_name, true);
                    Some(BuiltinTarget::GlobalFunction {
                        context,
                        name: func_name,
                        param: None,
                    })
                }
            }
            Self::Callable(Callable(CallableInner::IntrinsicFunction(func, _))) => {
                let func_name = func.name(db).as_str().to_string();
                if let Some(parent) = find_intrinsic_method_parent(db, *func) {
                    Some(BuiltinTarget::Type {
                        name: parent.to_string(),
                        member: Some(func_name),
                        param: None,
                    })
                } else {
                    Some(BuiltinTarget::IntrinsicFunction {
                        name: func_name,
                        param: None,
                    })
                }
            }
            Self::Callable(Callable(CallableInner::Provider(Provider::Builtin(bp)))) => {
                Some(BuiltinTarget::Provider {
                    name: bp.name(db).as_str().to_string(),
                    field: None,
                    param: None,
                })
            }
            Self::Variable(var) if !var.is_user_defined() => {
                let context = resolve_global_context_for_file(db, file, name, false);
                let globals = builtin_globals(db);
                let api = match context {
                    BuiltinGlobalContext::Bzl => globals.bzl_globals(db),
                    BuiltinGlobalContext::Module => globals.bzlmod_globals(db),
                    BuiltinGlobalContext::Repo => globals.repo_globals(db),
                    BuiltinGlobalContext::Workspace => globals.workspace_globals(db),
                    BuiltinGlobalContext::Cquery => globals.cquery_globals(db),
                    BuiltinGlobalContext::Vendor => globals.vendor_globals(db),
                };
                if let Some(type_ref) = api.variables.get(name) {
                    if let TypeRef::Provider(bp) = type_ref {
                        return Some(BuiltinTarget::Provider {
                            name: bp.name(db).as_str().to_string(),
                            field: None,
                            param: None,
                        });
                    }
                    let (ty, _) = resolve_builtin_type_ref(db, type_ref);
                    if let TyKind::BuiltinType(bt, _) = ty.kind() {
                        return Some(BuiltinTarget::Type {
                            name: bt.name(db).as_str().to_string(),
                            member: None,
                            param: None,
                        });
                    }
                }
                Some(BuiltinTarget::GlobalVariable {
                    context,
                    name: name.to_string(),
                })
            }
            _ => None,
        }
    }
}

impl From<scope::ScopeDef> for ScopeDef {
    fn from(value: scope::ScopeDef) -> Self {
        match value {
            scope::ScopeDef::Function(it) => Self::Callable(it.into()),
            scope::ScopeDef::IntrinsicFunction(it) => {
                Self::Callable(Callable(CallableInner::IntrinsicFunction(it, None)))
            }
            scope::ScopeDef::BuiltinFunction(it) => Self::Callable(it.into()),
            scope::ScopeDef::Variable(it) => Self::Variable(Variable {
                expr: Some(InFile {
                    file: it.file,
                    value: it.expr,
                }),
            }),
            scope::ScopeDef::BuiltinVariable(type_ref) => match type_ref {
                TypeRef::Provider(provider) => Self::Callable(Callable(CallableInner::Provider(
                    Provider::Builtin(provider),
                ))),
                _ => Self::Variable(Variable { expr: None }),
            },
            scope::ScopeDef::Parameter(ParameterDef { func, index }) => {
                Self::Parameter(Param(ParamInner::Param { func, index }))
            }
            scope::ScopeDef::LoadItem(def) => Self::LoadItem(LoadItem {
                id: InFile {
                    file: def.file,
                    value: def.load_item,
                },
            }),
        }
    }
}

#[allow(clippy::clone_on_copy)]
#[salsa::tracked]
pub(crate) fn lower(db: &dyn Db, file: File) -> ModuleInfo {
    let parse = parse(db, file);
    let (module, source_map) = Module::new_with_source_map(db, file, parse.tree(db));
    ModuleInfo::new(db, file, module, source_map)
}

/// Shortcut to immediately access a `lower` query's `Module`.
pub(crate) fn module(db: &dyn Db, file: File) -> &Module {
    lower(db, file).module(db)
}

/// Shortcut to immediately access a `lower` query's `ModuleSourceMap`.
pub(crate) fn source_map(db: &dyn Db, file: File) -> &ModuleSourceMap {
    lower(db, file).source_map(db)
}
