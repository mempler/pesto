//! Partially replicates the "completions" API in the LSP specification.

use std::collections::HashSet;
use std::fmt::Write as _;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::FileId;
use pesto_common::LoadItemCandidateKind;
use pesto_hir::Db;
use pesto_hir::DisplayWithDb;
use pesto_hir::Name;
use pesto_hir::Param;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::SyntaxKind::*;
use pesto_syntax::SyntaxNode;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;
use pesto_syntax::parse_module;
use rustc_hash::FxHashMap;

use crate::Database;
use crate::FilePosition;
use crate::build_targets;
use crate::bzlmod;
use crate::util::unindent_doc;

const COMPLETION_MARKER: &str = "__PESTO_COMPLETION_MARKER";

const BUILTIN_TYPE_NAMES: &[&str] = &[
    "None", "NoneType", "Any", "bool", "int", "float", "string", "bytes", "list", "tuple", "dict",
    "range", "set", "Optional", "Union", "Sequence", "Iterable", "Callable", "callable", "depset",
    "Target", "rule", "macro", "struct", "Label",
];

const NON_FILE_BUILD_ATTRS: &[&str] = &[
    "name",
    "visibility",
    "tags",
    "copts",
    "cxxopts",
    "conlyopts",
    "linkopts",
    "defines",
    "local_defines",
    "features",
    "deprecation",
    "distribs",
    "licenses",
    "exec_compatible_with",
    "target_compatible_with",
    "mnemonic",
    "cmd",
    "message",
    "outs",
    "size",
    "timeout",
    "compatible_with",
    "restricted_to",
    "test_suite",
    "shard_count",
    "flaky",
    "local",
    "args",
    "env",
];

const MAX_PACKAGE_FILE_DEPTH: usize = 4;
const MAX_PACKAGE_FILES: usize = 256;
const MAX_AUTO_IMPORT_ITEMS: usize = 500;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CompletionItem {
    pub label: String,
    pub kind: CompletionItemKind,
    pub mode: Option<CompletionMode>,
    pub filter_text: Option<String>,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub is_snippet: bool,
    pub additional_text_edits: Vec<TextEdit>,
    pub(crate) relevance: CompletionRelevance,
}

impl std::fmt::Debug for CompletionItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("CompletionItem");
        s.field("label", &self.label)
            .field("kind", &self.kind)
            .field("mode", &self.mode)
            .field("filter_text", &self.filter_text)
            .field("detail", &self.detail)
            .field("documentation", &self.documentation)
            .field("is_snippet", &self.is_snippet)
            .field("relevance", &self.relevance);
        if !self.additional_text_edits.is_empty() {
            s.field("additional_text_edits", &self.additional_text_edits);
        }
        s.finish()
    }
}

fn format_doc(doc: Option<String>) -> Option<String> {
    doc.filter(|s| !s.is_empty()).map(|s| unindent_doc(&s))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CompletionRelevance {
    Ranked(u16),
    Parameter,
    VariableOrKeyword,
    Builtin,
    AutoImport,
}

impl CompletionRelevance {
    fn sort_prefix(self) -> String {
        match self {
            Self::Ranked(rank) => format!("0-{rank:05}"),
            Self::Parameter => "1".to_string(),
            Self::VariableOrKeyword => "2".to_string(),
            Self::Builtin => "3".to_string(),
            Self::AutoImport => "4".to_string(),
        }
    }
}

impl CompletionItem {
    pub fn sort_text(&self) -> String {
        format!("{}-{}", self.relevance.sort_prefix(), self.label)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Edit {
    TextEdit(TextEdit),
    InsertReplaceEdit(InsertReplaceEdit),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextEdit {
    pub range: TextRange,
    pub new_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InsertReplaceEdit {
    pub new_text: String,
    pub insert: TextRange,
    pub replace: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CompletionMode {
    InsertText(String),
    TextEdit(Edit),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CompletionItemKind {
    Function,
    Field,
    Variable,
    Class,
    Module,
    Keyword,
    File,
    Folder,
    Constant,
}

enum CompletionAnalysis {
    Name(NameContext),
    NameRef(NameRefContext),
    String(StringContext),
    Type { file_id: FileId, pos: TextSize },
}

enum NameContext {
    Def,
    Dot { receiver_ty: Type },
}

struct NameRefContext {
    names: FxHashMap<Name, ScopeDef>,
    params: Vec<(Param, Type)>,
    extra_kwarg_keys: Vec<(String, Type)>,
    is_in_def: bool,
    is_in_for: bool,
    is_lone_expr: bool,
    is_loop_variable: bool,
    extension_proxy_bindings: Option<std::collections::HashMap<String, (String, String)>>,
}

enum StringContext {
    LoadModule {
        file_id: FileId,
        text: ast::String,
    },
    LoadItem {
        file_id: FileId,
        load_stmt: ast::LoadStmt,
    },
    DictKey {
        file_id: FileId,
        lhs: ast::Expression,
    },
    Label {
        file_id: FileId,
        text: Box<str>,
    },
    PackageFile {
        file_id: FileId,
        text: ast::String,
    },
    ModuleName {
        text: ast::String,
        prefer_declared: bool,
        declared_modules: Vec<String>,
    },
    ModuleVersion {
        module_name: String,
        text: ast::String,
    },
    ModuleExtensionSymbol {
        file_id: FileId,
        bzl_file: String,
        is_repo_rule: bool,
        text: ast::String,
    },
    UseRepoName {
        directive: String,
        bzl_file: String,
        ext_name: String,
        is_kw_value: bool,
        already_imported: HashSet<String>,
        visible_repos: Vec<(String, &'static str)>,
        tag_declared_repos: Vec<String>,
        text: ast::String,
    },
    ModuleFileLabel {
        file_id: FileId,
        is_include: bool,
        visible_repos: Vec<(String, &'static str)>,
        text: ast::String,
    },
    ModuleToolchainLabel {
        file_id: FileId,
        visible_repos: Vec<(String, &'static str)>,
        text: ast::String,
    },
}

struct CompletionContext {
    analysis: CompletionAnalysis,
}

pub(crate) fn completions(
    db: &Database,
    pos: FilePosition,
    trigger_character: Option<String>,
    allow_snippets: bool,
) -> Option<Vec<CompletionItem>> {
    if let Some(file) = db.get_file(pos.file_id) {
        match file.api_context(db) {
            APIContext::Bazelrc => {
                return crate::bazelrc::completions(db, pos, trigger_character, allow_snippets);
            }
            APIContext::Bazeliskrc => {
                return crate::bazeliskrc::completions(db, pos, trigger_character, allow_snippets);
            }
            _ => {}
        }
    }
    let ctx = CompletionContext::new(db, pos, trigger_character.clone())?;
    let mut items = Vec::new();

    match ctx.analysis {
        CompletionAnalysis::NameRef(NameRefContext {
            names,
            params,
            extra_kwarg_keys,
            is_lone_expr,
            is_in_def,
            is_in_for,
            is_loop_variable,
            extension_proxy_bindings,
        }) => {
            // Add completions for parameter names (excluding arg list and kwarg dict parameters).
            for (param, name, ty) in params
                .iter()
                .filter(|(param, _)| {
                    !param.is_args_list(db)
                        && !param.is_kwargs_dict(db)
                        && !param.is_positional_only(db)
                })
                .filter_map(|(param, ty)| match param.name(db) {
                    Some(name) if !name.is_missing() => Some((param, name, ty)),
                    _ => None,
                })
            {
                items.push(CompletionItem {
                    label: format!("{}=", name.as_str()),
                    kind: CompletionItemKind::Variable,
                    mode: Some(CompletionMode::InsertText(format!("{} = ", name.as_str()))),
                    detail: Some(ty.display(db).to_string()),
                    documentation: format_doc(param.doc(db)),
                    is_snippet: false,
                    relevance: CompletionRelevance::Parameter,
                    filter_text: None,
                    additional_text_edits: Vec::new(),
                });
            }

            // Add completions for extra inferred **kwargs keys.
            for (key, ty) in extra_kwarg_keys {
                items.push(CompletionItem {
                    label: format!("{key}="),
                    kind: CompletionItemKind::Variable,
                    mode: Some(CompletionMode::InsertText(format!("{key} = "))),
                    detail: (!ty.is_unknown_or_any()).then(|| ty.display(db).to_string()),
                    documentation: None,
                    is_snippet: false,
                    relevance: CompletionRelevance::Parameter,
                    filter_text: None,
                    additional_text_edits: Vec::new(),
                });
            }

            if !is_loop_variable {
                add_globals(&mut items);
                for (name, def) in names {
                    let (detail, documentation) = if let ScopeDef::Callable(c) = &def {
                        (
                            Some(c.ty(db).display(db).to_string()),
                            format_doc(c.doc(db)),
                        )
                    } else {
                        let ty = def.ty(db);
                        (Some(ty.display(db).to_string()), format_doc(ty.doc(db)))
                    };
                    let mut detail = detail;
                    let mut relevance = if def.is_user_defined() {
                        CompletionRelevance::VariableOrKeyword
                    } else {
                        CompletionRelevance::Builtin
                    };
                    if let Some(bindings) = &extension_proxy_bindings {
                        if let Some((bzl_file, ext_name)) = bindings.get(name.as_str()) {
                            relevance = CompletionRelevance::Ranked(0);
                            detail =
                                Some(format!("module_extension_proxy ({bzl_file} % {ext_name})"));
                        } else if def.ty(db).is_module_extension_proxy() {
                            relevance = CompletionRelevance::Ranked(0);
                        }
                    }
                    let (mode, is_snippet) = if allow_snippets && is_lone_expr {
                        if let Some(snippet) =
                            module_directive_snippet(db, pos.file_id, name.as_str())
                        {
                            (Some(CompletionMode::InsertText(snippet.to_string())), true)
                        } else {
                            let ty = def.ty(db);
                            if ty.is_macro_or_rule() {
                                let mandatory: Vec<String> = ty
                                    .params(db)
                                    .into_iter()
                                    .filter(|(p, _)| {
                                        !p.is_args_list(db)
                                            && !p.is_kwargs_dict(db)
                                            && p.is_mandatory(db)
                                    })
                                    .filter_map(|(p, _)| {
                                        p.name(db)
                                            .filter(|n| !n.is_missing())
                                            .map(|n| n.to_string())
                                    })
                                    .collect();
                                if mandatory.is_empty() {
                                    (None, false)
                                } else {
                                    let mut snippet = format!("{name}(\n");
                                    for (idx, attr) in mandatory.iter().enumerate() {
                                        let tab = idx + 1;
                                        if attr == "name" {
                                            let _ = writeln!(snippet, "    name = \"${{{tab}}}\",");
                                        } else {
                                            let _ = writeln!(snippet, "    {attr} = ${{{tab}}},");
                                        }
                                    }
                                    snippet.push_str(")$0");
                                    (Some(CompletionMode::InsertText(snippet)), true)
                                }
                            } else {
                                (None, false)
                            }
                        }
                    } else {
                        (None, false)
                    };
                    items.push(CompletionItem {
                        label: name.to_string(),
                        kind: match &def {
                            ScopeDef::Callable(_) => CompletionItemKind::Function,
                            def if def.ty(db).is_callable() => CompletionItemKind::Function,
                            // All the global values in the Bazel builtins are modules.
                            ScopeDef::Variable(it) if !it.is_user_defined() => {
                                CompletionItemKind::Module
                            }
                            _ => CompletionItemKind::Variable,
                        },
                        mode,
                        detail,
                        documentation,
                        is_snippet,
                        relevance,
                        filter_text: None,
                        additional_text_edits: Vec::new(),
                    });
                }

                if is_lone_expr {
                    add_keywords(&mut items, is_in_def, is_in_for);
                }

                add_auto_import_completions(db, pos.file_id, &mut items);
            }
        }
        CompletionAnalysis::Name(NameContext::Dot { receiver_ty }) => {
            for (field, ty) in receiver_ty.fields(db) {
                items.push(CompletionItem {
                    label: field.name(db).to_string(),
                    kind: if ty.is_callable() {
                        CompletionItemKind::Function
                    } else {
                        CompletionItemKind::Field
                    },
                    mode: None,
                    detail: Some(ty.display(db).to_string()),
                    documentation: format_doc(Some(field.doc(db))),
                    relevance: CompletionRelevance::VariableOrKeyword,
                    filter_text: None,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                });
            }
        }
        CompletionAnalysis::Type { file_id, pos } => {
            let mut seen = HashSet::new();
            for name in BUILTIN_TYPE_NAMES {
                if seen.insert((*name).to_string()) {
                    items.push(CompletionItem {
                        label: name.to_string(),
                        kind: CompletionItemKind::Class,
                        mode: None,
                        detail: None,
                        documentation: None,
                        relevance: CompletionRelevance::VariableOrKeyword,
                        filter_text: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                    });
                }
            }
            let sema = Semantics::new(db);
            if let Some(file) = db.get_file(file_id) {
                for (name, doc) in sema.builtin_type_names() {
                    if seen.insert(name.clone()) {
                        items.push(CompletionItem {
                            label: name,
                            kind: CompletionItemKind::Class,
                            mode: None,
                            detail: Some("builtin type".to_string()),
                            documentation: format_doc(Some(doc)),
                            relevance: CompletionRelevance::Builtin,
                            filter_text: None,
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                        });
                    }
                }
                let scope = sema.scope_for_offset(file, pos);
                for (name, def) in scope.names() {
                    if def.ty(db).is_provider() && seen.insert(name.to_string()) {
                        items.push(CompletionItem {
                            label: name.to_string(),
                            kind: CompletionItemKind::Class,
                            mode: None,
                            detail: Some("provider".to_string()),
                            documentation: format_doc(def.ty(db).doc(db)),
                            relevance: CompletionRelevance::VariableOrKeyword,
                            filter_text: None,
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                        });
                    }
                }
            }
        }
        CompletionAnalysis::String(StringContext::LoadModule { file_id, text }) => {
            let (value, offset) = text.value_and_offset()?;
            let token_start = text.syntax().text_range().start() + TextSize::from(offset);
            for candidate in db.list_load_candidates(&value, file_id).ok()?? {
                let start = TextSize::from(value.rfind(['/', ':', '@']).map_or(0, |start| {
                    if candidate.replace_trailing_slash {
                        start
                    } else {
                        start + 1
                    }
                }) as u32);
                let end = TextSize::from(value.len() as u32);
                let (edit, filter_text) = if candidate.replace_trailing_slash {
                    (
                        Edit::InsertReplaceEdit(InsertReplaceEdit {
                            new_text: candidate.path.clone(),
                            insert: TextRange::new(token_start + start, token_start + end),
                            replace: TextRange::new(token_start + start, token_start + end),
                        }),
                        Some("/".to_string()),
                    )
                } else {
                    (
                        Edit::TextEdit(TextEdit {
                            range: TextRange::new(token_start + start, token_start + end),
                            new_text: candidate.path.clone(),
                        }),
                        None,
                    )
                };

                items.push(CompletionItem {
                    label: candidate.path,
                    kind: match candidate.kind {
                        LoadItemCandidateKind::Directory => CompletionItemKind::Folder,
                        LoadItemCandidateKind::File => CompletionItemKind::File,
                    },
                    mode: Some(CompletionMode::TextEdit(edit)),
                    detail: None,
                    documentation: None,
                    relevance: CompletionRelevance::VariableOrKeyword,
                    filter_text,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                });
            }
        }
        CompletionAnalysis::String(StringContext::LoadItem { file_id, load_stmt }) => {
            let sema = Semantics::new(db);
            let file = db.get_file(file_id)?;
            let loaded_file = sema.resolve_load_stmt(file, &load_stmt)?;
            let scope = sema.scope_for_module(loaded_file);
            for (name, def) in scope.exports() {
                let kind = match &def {
                    ScopeDef::Callable(it) if it.is_user_defined() => CompletionItemKind::Function,
                    ScopeDef::Variable(it) if it.is_user_defined() => {
                        if def.ty(db).is_callable() {
                            CompletionItemKind::Function
                        } else {
                            CompletionItemKind::Variable
                        }
                    }
                    _ => continue,
                };
                let (detail, documentation) = if let ScopeDef::Callable(c) = &def {
                    (
                        Some(c.ty(db).display(db).to_string()),
                        format_doc(c.doc(db)),
                    )
                } else {
                    let ty = def.ty(db);
                    (Some(ty.display(db).to_string()), format_doc(ty.doc(db)))
                };
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind,
                    mode: None,
                    detail,
                    documentation,
                    relevance: CompletionRelevance::VariableOrKeyword,
                    filter_text: None,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                });
            }
        }
        CompletionAnalysis::String(StringContext::DictKey { file_id, lhs }) => {
            let sema = Semantics::new(db);
            let file = db.get_file(file_id)?;
            let ty = sema.type_of_expr(file, &lhs)?;

            for (key, val_ty) in ty.known_keys_with_tys(db)? {
                items.push(CompletionItem {
                    label: key,
                    kind: CompletionItemKind::Constant,
                    mode: None,
                    detail: (!val_ty.is_unknown_or_any()).then(|| val_ty.display(db).to_string()),
                    documentation: None,
                    relevance: CompletionRelevance::VariableOrKeyword,
                    filter_text: None,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                });
            }
        }

        CompletionAnalysis::String(StringContext::ModuleName {
            text,
            prefer_declared,
            declared_modules,
        }) => {
            let edit_range = bzlmod::inner_string_range(&text);
            let declared_set: HashSet<&str> = declared_modules.iter().map(String::as_str).collect();
            let mut modules = db.module_registry.list_modules();
            if prefer_declared {
                for m in &declared_modules {
                    if !modules.iter().any(|x| x == m) {
                        modules.push(m.clone());
                    }
                }
            }
            for name in modules {
                let is_declared = declared_set.contains(name.as_str());
                let relevance = if prefer_declared {
                    CompletionRelevance::Ranked(u16::from(!is_declared))
                } else {
                    CompletionRelevance::Ranked(0)
                };
                let mode = edit_range.map(|range| {
                    CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                        range,
                        new_text: name.clone(),
                    }))
                });
                let detail = if prefer_declared && is_declared {
                    Some("declared in MODULE.bazel".to_string())
                } else {
                    Some("BCR module".to_string())
                };
                items.push(CompletionItem {
                    label: name,
                    kind: CompletionItemKind::Module,
                    mode,
                    filter_text: None,
                    detail,
                    documentation: None,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                    relevance,
                });
            }
        }
        CompletionAnalysis::String(StringContext::ModuleVersion { module_name, text }) => {
            let edit_range = bzlmod::inner_string_range(&text);
            let meta = db.module_registry.module_metadata(&module_name, true);
            let resolved = db.module_registry.resolved_version(&module_name);
            let latest = meta
                .as_ref()
                .and_then(|m| m.latest_non_yanked_version())
                .map(ToString::to_string);

            let doc = meta.as_ref().map(|m| {
                let mut parts = Vec::new();
                if let Some(hp) = &m.homepage {
                    parts.push(format!("Homepage: {hp}"));
                }
                if let Some(repo) = m.repository.first() {
                    parts.push(format!("Repository: {repo}"));
                }
                parts.push(format!(
                    "Registry: https://registry.bazel.build/modules/{module_name}"
                ));
                parts.join("\n\n")
            });

            if let Some(meta) = meta {
                for (idx, version) in meta.versions.iter().enumerate() {
                    let yanked = meta.yank_reason(version);
                    let is_latest = latest.as_deref() == Some(version.as_str());
                    let is_resolved = resolved
                        .as_ref()
                        .is_some_and(|r| r.version == version.as_str());
                    let mut tags = Vec::new();
                    if is_latest {
                        tags.push("latest".to_string());
                    }
                    if is_resolved {
                        tags.push("resolved".to_string());
                    }
                    if let Some(reason) = yanked {
                        if reason.is_empty() {
                            tags.push("yanked".to_string());
                        } else {
                            tags.push(format!("yanked: {reason}"));
                        }
                    }
                    let rank = if yanked.is_some() {
                        10000u16.saturating_add(idx as u16)
                    } else {
                        idx as u16
                    };
                    let mode = edit_range.map(|range| {
                        CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range,
                            new_text: version.clone(),
                        }))
                    });
                    items.push(CompletionItem {
                        label: version.clone(),
                        kind: CompletionItemKind::Constant,
                        mode,
                        filter_text: None,
                        detail: (!tags.is_empty()).then(|| tags.join(" · ")),
                        documentation: doc.clone(),
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(rank),
                    });
                }
            } else if let Some(res) = resolved {
                let mode = edit_range.map(|range| {
                    CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                        range,
                        new_text: res.version.clone(),
                    }))
                });
                items.push(CompletionItem {
                    label: res.version,
                    kind: CompletionItemKind::Constant,
                    mode,
                    filter_text: None,
                    detail: Some("resolved".to_string()),
                    documentation: doc,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                    relevance: CompletionRelevance::Ranked(0),
                });
            }
        }
        CompletionAnalysis::String(StringContext::ModuleFileLabel {
            file_id,
            is_include,
            visible_repos,
            text,
        }) => {
            let value = text.value().unwrap_or_default();
            let edit_range = bzlmod::inner_string_range(&text);
            if is_include && value.is_empty() {
                if let Ok(Some(candidates)) = db.list_load_candidates("//", file_id) {
                    for candidate in candidates {
                        let new_text = format!("//{}", candidate.path);
                        let mode = edit_range.map(|range| {
                            CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range,
                                new_text: new_text.clone(),
                            }))
                        });
                        items.push(CompletionItem {
                            label: new_text,
                            kind: match candidate.kind {
                                LoadItemCandidateKind::Directory => CompletionItemKind::Folder,
                                LoadItemCandidateKind::File => CompletionItemKind::File,
                            },
                            mode,
                            detail: None,
                            documentation: None,
                            relevance: CompletionRelevance::Ranked(0),
                            filter_text: None,
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                        });
                    }
                }
            } else if !is_include
                && (value.is_empty() || (value.starts_with('@') && !value.contains("//")))
            {
                let mut seen = HashSet::new();
                let mut repos: Vec<(String, &'static str)> = Vec::new();
                for (r, src) in visible_repos {
                    if seen.insert(r.clone()) {
                        repos.push((r, src));
                    }
                }
                if let Ok(Some(candidates)) = db.list_load_candidates("@", file_id) {
                    for c in candidates {
                        if seen.insert(c.path.clone()) {
                            repos.push((c.path, "external repo"));
                        }
                    }
                }
                if value.is_empty() {
                    items.push(CompletionItem {
                        label: "//".to_string(),
                        kind: CompletionItemKind::Folder,
                        mode: edit_range.map(|range| {
                            CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range,
                                new_text: "//".to_string(),
                            }))
                        }),
                        detail: Some("current workspace".to_string()),
                        documentation: None,
                        relevance: CompletionRelevance::Ranked(0),
                        filter_text: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                    });
                    for (repo, src) in repos {
                        let new_text = format!("@{repo}//");
                        items.push(CompletionItem {
                            label: new_text.clone(),
                            kind: CompletionItemKind::Module,
                            mode: edit_range.map(|range| {
                                CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                    range,
                                    new_text,
                                }))
                            }),
                            detail: Some(src.to_string()),
                            documentation: None,
                            relevance: CompletionRelevance::Ranked(1),
                            filter_text: None,
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                        });
                    }
                } else {
                    let after_at_range = edit_range.map(|r| {
                        let at_start = r.start() + TextSize::from(1);
                        TextRange::new(at_start.min(r.end()), r.end())
                    });
                    for (repo, src) in repos {
                        let new_text = format!("{repo}//");
                        items.push(CompletionItem {
                            label: format!("@{repo}//"),
                            kind: CompletionItemKind::Module,
                            mode: after_at_range.map(|range| {
                                CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                    range,
                                    new_text,
                                }))
                            }),
                            detail: Some(src.to_string()),
                            documentation: None,
                            relevance: CompletionRelevance::Ranked(0),
                            filter_text: Some(format!("@{repo}//")),
                            is_snippet: false,
                            additional_text_edits: Vec::new(),
                        });
                    }
                }
            } else {
                add_load_module_completions(db, file_id, &text, &mut items);
            }
        }
        CompletionAnalysis::String(StringContext::ModuleExtensionSymbol {
            file_id,
            bzl_file,
            is_repo_rule,
            text,
        }) => {
            let edit_range = bzlmod::inner_string_range(&text);
            let sema = Semantics::new(db);
            let loaded_file = db.load_file(&bzl_file, file_id).ok()??;
            let scope = sema.scope_for_module(loaded_file);
            for (name, def) in scope.exports() {
                if name.as_str().starts_with('_') || !def.is_user_defined() {
                    continue;
                }
                let ty = def.ty(db);
                let ty_str = ty.display(db).to_string();
                let is_match = if is_repo_rule {
                    ty.is_repository_rule() || ty_str.contains("repository_rule")
                } else {
                    ty.is_module_extension() || ty_str.contains("module_extension")
                };
                let mut doc = format_doc(ty.doc(db));
                if !is_repo_rule {
                    let tags: Vec<String> = ty
                        .fields(db)
                        .into_iter()
                        .map(|(f, _)| format!("`{}`", f.name(db)))
                        .collect();
                    if !tags.is_empty() {
                        let tags_line = format!("Tags: {}", tags.join(", "));
                        doc = Some(match doc {
                            Some(existing) => format!("{existing}\n\n{tags_line}"),
                            None => tags_line,
                        });
                    }
                }
                let mode = edit_range.map(|range| {
                    CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                        range,
                        new_text: name.to_string(),
                    }))
                });
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind: if is_match {
                        CompletionItemKind::Function
                    } else {
                        CompletionItemKind::Variable
                    },
                    mode,
                    filter_text: None,
                    detail: Some(ty_str),
                    documentation: doc,
                    is_snippet: false,
                    additional_text_edits: Vec::new(),
                    relevance: CompletionRelevance::Ranked(u16::from(!is_match)),
                });
            }
        }
        CompletionAnalysis::String(StringContext::UseRepoName {
            directive,
            bzl_file,
            ext_name,
            is_kw_value,
            already_imported,
            visible_repos,
            tag_declared_repos,
            text,
        }) => {
            let edit_range = bzlmod::inner_string_range(&text);
            let current_val = text.value().unwrap_or_default();
            if directive == "inject_repo" || (directive == "override_repo" && is_kw_value) {
                for (repo, src) in visible_repos {
                    items.push(CompletionItem {
                        label: repo.clone(),
                        kind: CompletionItemKind::Module,
                        mode: edit_range.map(|range| {
                            CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range,
                                new_text: repo,
                            }))
                        }),
                        filter_text: None,
                        detail: Some(src.to_string()),
                        documentation: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(0),
                    });
                }
            } else {
                let mut seen = HashSet::new();
                for spec in db
                    .module_registry
                    .extension_generated_repo_specs(&bzl_file, &ext_name)
                {
                    if already_imported.contains(&spec.name) && spec.name != current_val.as_ref() {
                        continue;
                    }
                    if !seen.insert(spec.name.clone()) {
                        continue;
                    }
                    let detail = spec
                        .repo_rule_id
                        .as_deref()
                        .and_then(|id| id.split_once('%').map(|(_, rule)| rule.to_string()))
                        .unwrap_or_else(|| "generated repo".to_string());
                    let mode = edit_range.map(|range| {
                        CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range,
                            new_text: spec.name.clone(),
                        }))
                    });
                    items.push(CompletionItem {
                        label: spec.name,
                        kind: CompletionItemKind::Module,
                        mode,
                        filter_text: None,
                        detail: Some(detail),
                        documentation: spec.repo_rule_id.map(|id| format!("Repo rule: `{id}`")),
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(0),
                    });
                }
                for repo in tag_declared_repos {
                    if already_imported.contains(&repo) && repo != current_val.as_ref() {
                        continue;
                    }
                    if !seen.insert(repo.clone()) {
                        continue;
                    }
                    let mode = edit_range.map(|range| {
                        CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range,
                            new_text: repo.clone(),
                        }))
                    });
                    items.push(CompletionItem {
                        label: repo,
                        kind: CompletionItemKind::Module,
                        mode,
                        filter_text: None,
                        detail: Some("declared on extension tag".to_string()),
                        documentation: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(1),
                    });
                }
            }
        }
        CompletionAnalysis::String(StringContext::ModuleToolchainLabel {
            file_id,
            visible_repos,
            text,
        }) => {
            let value = text.value().unwrap_or_default();
            if value.starts_with("//") || value.starts_with(':') {
                add_label_completions(db, file_id, &value, &mut items);
            } else if value.starts_with('@') && value.contains("//") {
                add_load_module_completions(db, file_id, &text, &mut items);
            } else {
                let edit_range = bzlmod::inner_string_range(&text);
                for (repo, src) in visible_repos {
                    let rank = u16::from(src != "use_repo");
                    let label = format!("@{repo}//:all");
                    items.push(CompletionItem {
                        label: label.clone(),
                        kind: CompletionItemKind::Module,
                        mode: edit_range.map(|range| {
                            CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                                range,
                                new_text: label,
                            }))
                        }),
                        filter_text: None,
                        detail: Some(src.to_string()),
                        documentation: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                        relevance: CompletionRelevance::Ranked(rank),
                    });
                }
            }
        }
        CompletionAnalysis::String(StringContext::Label { file_id, text }) => {
            if matches!(trigger_character.as_deref(), Some("@")) {
                return None;
            }
            add_label_completions(db, file_id, &text, &mut items);
        }
        CompletionAnalysis::String(StringContext::PackageFile { file_id, text }) => {
            if let Some(pkg_dir) = db.resolve_package_dir(file_id) {
                let edit_range = bzlmod::inner_string_range(&text);
                let mut files = Vec::new();
                collect_package_files(&pkg_dir, &pkg_dir, 0, &mut files);
                files.sort();
                for rel_path in files {
                    let mode = edit_range.map(|range| {
                        CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                            range,
                            new_text: rel_path.clone(),
                        }))
                    });
                    items.push(CompletionItem {
                        label: rel_path,
                        kind: CompletionItemKind::File,
                        mode,
                        detail: Some("package file".to_string()),
                        documentation: None,
                        relevance: CompletionRelevance::VariableOrKeyword,
                        filter_text: None,
                        is_snippet: false,
                        additional_text_edits: Vec::new(),
                    });
                }
            }
        }
        _ => {}
    }

    Some(items)
}

fn is_private_auto_import_label(label: &str, same_package_prefix: Option<&str>) -> bool {
    let is_private_seg = label.contains("/private/")
        || label.contains("/internal/")
        || label.contains(":private/")
        || label.contains(":internal/")
        || label.contains("/private:")
        || label.contains("/internal:");
    if !is_private_seg {
        return false;
    }
    if label.starts_with('@') {
        return true;
    }
    if let Some(prefix) = same_package_prefix {
        return !label.starts_with(prefix);
    }
    true
}

fn add_auto_import_completions(db: &Database, file_id: FileId, items: &mut Vec<CompletionItem>) {
    let Some(file) = db.get_file(file_id) else {
        return;
    };
    if !matches!(
        file.api_context(db),
        APIContext::Build | APIContext::Bzl | APIContext::Scl
    ) {
        return;
    }
    let sema = Semantics::new(db);
    let parse = sema.parse(file);
    let root = parse.syntax(db);
    let source_text = root.text().to_string();

    let in_scope: HashSet<String> = items.iter().map(|item| item.label.clone()).collect();
    let current_label = db.resolve_file_label(file_id);
    let same_package_prefix = current_label
        .as_deref()
        .and_then(|lbl| lbl.split_once(':').map(|(pkg, _)| format!("{pkg}:")));

    let mut file_ids: Vec<FileId> = db.files.iter().map(|entry| *entry.key()).collect();
    file_ids.sort_by_key(|id| id.0);

    let mut seen_pair: HashSet<(String, String)> = HashSet::new();
    let mut added = 0usize;

    for other_id in file_ids {
        if added >= MAX_AUTO_IMPORT_ITEMS {
            break;
        }
        if other_id == file_id {
            continue;
        }
        let Some(other_file) = db.get_file(other_id) else {
            continue;
        };
        if !matches!(
            other_file.api_context(db),
            APIContext::Bzl | APIContext::Scl
        ) {
            continue;
        }
        let Some(label) = db.resolve_file_label(other_id) else {
            continue;
        };
        if is_private_auto_import_label(&label, same_package_prefix.as_deref()) {
            continue;
        }
        for (name, def) in sema.scope_for_module(other_file).exports() {
            if added >= MAX_AUTO_IMPORT_ITEMS {
                break;
            }
            let sym = name.as_str();
            if sym.starts_with('_') || in_scope.contains(sym) {
                continue;
            }
            let key = (sym.to_string(), label.clone());
            if !seen_pair.insert(key) {
                continue;
            }
            let Some(edit) =
                crate::code_actions::make_load_import_edit(&root, &source_text, &label, sym)
            else {
                continue;
            };
            // Generated repositories can re-export hundreds of packages.
            // Listing a candidate should not resolve every transitive load.
            let (kind, documentation) = match &def {
                ScopeDef::Callable(c) => (CompletionItemKind::Function, format_doc(c.doc(db))),
                _ if other_file.is_external(db) => (CompletionItemKind::Variable, None),
                _ => {
                    let ty = def.ty(db);
                    let kind = if ty.is_callable() {
                        CompletionItemKind::Function
                    } else {
                        CompletionItemKind::Variable
                    };
                    (kind, format_doc(ty.doc(db)))
                }
            };
            items.push(CompletionItem {
                label: sym.to_string(),
                kind,
                mode: None,
                filter_text: None,
                detail: Some(format!("Auto-import from {label}")),
                documentation,
                is_snippet: false,
                additional_text_edits: vec![edit],
                relevance: CompletionRelevance::AutoImport,
            });
            added += 1;
        }
    }
}

fn dir_contains_build_file(dir: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_type().is_ok_and(|ft| ft.is_file())
            && entry
                .file_name()
                .to_str()
                .is_some_and(pesto_bazel::is_build_file_name)
    })
}

fn collect_package_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > MAX_PACKAGE_FILE_DEPTH || out.len() >= MAX_PACKAGE_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_PACKAGE_FILES {
            break;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            if !dir_contains_build_file(&path) {
                collect_package_files(root, &path, depth + 1, out);
            }
        } else if ft.is_file()
            && !pesto_bazel::is_build_file_name(name)
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(
                rel.to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
    }
}

fn add_load_module_completions(
    db: &Database,
    file_id: FileId,
    text: &ast::String,
    items: &mut Vec<CompletionItem>,
) {
    let Some((value, offset)) = text.value_and_offset() else {
        return;
    };
    let token_start = text.syntax().text_range().start() + TextSize::from(offset);
    let Ok(Some(candidates)) = db.list_load_candidates(&value, file_id) else {
        return;
    };
    for candidate in candidates {
        let start = TextSize::from(value.rfind(['/', ':', '@']).map_or(0, |start| {
            if candidate.replace_trailing_slash {
                start
            } else {
                start + 1
            }
        }) as u32);
        let end = TextSize::from(value.len() as u32);
        let (edit, filter_text) = if candidate.replace_trailing_slash {
            (
                Edit::InsertReplaceEdit(InsertReplaceEdit {
                    new_text: candidate.path.clone(),
                    insert: TextRange::new(token_start + start, token_start + end),
                    replace: TextRange::new(token_start + start, token_start + end),
                }),
                Some("/".to_string()),
            )
        } else {
            (
                Edit::TextEdit(TextEdit {
                    range: TextRange::new(token_start + start, token_start + end),
                    new_text: candidate.path.clone(),
                }),
                None,
            )
        };

        items.push(CompletionItem {
            label: candidate.path,
            kind: match candidate.kind {
                LoadItemCandidateKind::Directory => CompletionItemKind::Folder,
                LoadItemCandidateKind::File => CompletionItemKind::File,
            },
            mode: Some(CompletionMode::TextEdit(edit)),
            detail: None,
            documentation: None,
            relevance: CompletionRelevance::VariableOrKeyword,
            filter_text,
            is_snippet: false,
            additional_text_edits: Vec::new(),
        });
    }
}

fn add_label_completions(
    db: &Database,
    file_id: FileId,
    text: &str,
    items: &mut Vec<CompletionItem>,
) {
    let package = db.resolve_build_file(file_id).unwrap_or_default();
    let is_relative = text.starts_with(':');
    let prefix = strip_last_package_or_target(text);
    let has_target = text.contains(':');
    let mut seen_packages = HashSet::<&str>::new();

    let mut all_targets: HashSet<String> = db.get_all_workspace_targets().iter().cloned().collect();
    for target in build_targets::all_indexed_targets(db) {
        all_targets.insert(format!("//{}:{}", target.package, target.name));
    }
    let mut sorted_targets: Vec<String> = all_targets.into_iter().collect();
    sorted_targets.sort();

    for target in &sorted_targets {
        let Some(remaining) = (if is_relative {
            target
                .strip_prefix("//")
                .and_then(|res| res.strip_prefix(&package))
                .and_then(|res| res.strip_prefix(prefix))
        } else {
            target.strip_prefix(prefix)
        }) else {
            continue;
        };

        if has_target {
            items.push(CompletionItem {
                label: remaining.to_string(),
                kind: CompletionItemKind::Field,
                mode: None,
                detail: None,
                documentation: None,
                is_snippet: false,
                relevance: CompletionRelevance::VariableOrKeyword,
                filter_text: None,
                additional_text_edits: Vec::new(),
            });
        } else if let Some(index) = remaining.find(['/', ':']) {
            let package = &remaining[..index];
            if !package.is_empty() && !seen_packages.contains(package) {
                seen_packages.insert(package);
                items.push(CompletionItem {
                    label: package.to_string(),
                    kind: CompletionItemKind::Folder,
                    mode: None,
                    detail: None,
                    documentation: None,
                    is_snippet: false,
                    relevance: CompletionRelevance::VariableOrKeyword,
                    filter_text: None,
                    additional_text_edits: Vec::new(),
                });
            }
        }
    }
}

pub(crate) fn add_globals(items: &mut Vec<CompletionItem>) {
    let add_global = &mut |global: &'static str| {
        items.push(CompletionItem {
            label: global.to_string(),
            kind: CompletionItemKind::Keyword,
            mode: None,
            detail: None,
            documentation: None,
            is_snippet: false,
            relevance: CompletionRelevance::VariableOrKeyword,
            filter_text: None,
            additional_text_edits: Vec::new(),
        });
    };
    add_global("True");
    add_global("False");
    add_global("None");
}

fn add_keywords(items: &mut Vec<CompletionItem>, is_in_def: bool, is_in_for: bool) {
    let add_keyword = &mut |keyword: &'static str| {
        items.push(CompletionItem {
            label: keyword.to_string(),
            kind: CompletionItemKind::Keyword,
            mode: None,
            detail: None,
            documentation: None,
            is_snippet: false,
            relevance: CompletionRelevance::VariableOrKeyword,
            filter_text: None,
            additional_text_edits: Vec::new(),
        });
    };
    add_keyword("def");
    add_keyword("if");
    add_keyword("for");
    add_keyword("load");
    add_keyword("pass");
    add_keyword("lambda");

    if is_in_def {
        add_keyword("return");
    }

    if is_in_for {
        add_keyword("break");
        add_keyword("continue");
    }
}

fn module_directive_snippet(db: &dyn Db, file_id: FileId, name: &str) -> Option<&'static str> {
    if db.get_file(file_id)?.api_context(db) != APIContext::Module {
        return None;
    }
    Some(match name {
        "bazel_dep" => "bazel_dep(name = \"${1}\", version = \"${2}\")$0",
        "use_extension" => "${1:ext} = use_extension(\"${2}\", \"${3}\")$0",
        "use_repo" => "use_repo(${1:ext}, \"${2}\")$0",
        "single_version_override" => {
            "single_version_override(\n    module_name = \"${1}\",\n    version = \"${2}\",\n)$0"
        }
        "local_path_override" => {
            "local_path_override(\n    module_name = \"${1}\",\n    path = \"${2}\",\n)$0"
        }
        "git_override" => {
            "git_override(\n    module_name = \"${1}\",\n    remote = \"${2}\",\n    commit = \"${3}\",\n)$0"
        }
        "archive_override" => {
            "archive_override(\n    module_name = \"${1}\",\n    urls = [\"${2}\"],\n    integrity = \"${3}\",\n)$0"
        }
        _ => return None,
    })
}

fn maybe_str_context(
    db: &dyn Db,
    file_id: FileId,
    root: &SyntaxNode,
    pos: TextSize,
) -> Option<StringContext> {
    let token = root.token_at_offset(pos).right_biased()?;
    let text = ast::String::cast(token.clone())?;
    let parent = token.parent()?;

    if ast::LoadModule::can_cast(parent.kind()) {
        return Some(StringContext::LoadModule { file_id, text });
    } else if ast::LoadItem::can_cast(parent.kind()) {
        let load_stmt = ast::LoadStmt::cast(parent.parent()?)?;
        return Some(StringContext::LoadItem { file_id, load_stmt });
    } else if let Some(expr) = ast::LiteralExpr::cast(parent) {
        if let Some(parent_node) = expr.syntax().parent() {
            if let Some(index_expr) = ast::IndexExpr::cast(parent_node.clone())
                && index_expr.index() == Some(ast::Expression::Literal(expr.clone()))
            {
                return Some(StringContext::DictKey {
                    file_id,
                    lhs: index_expr.lhs()?,
                });
            }
            if let Some(simple_arg) = ast::SimpleArgument::cast(parent_node.clone())
                && let Some(args_node) = simple_arg.syntax().parent().and_then(ast::Arguments::cast)
                && args_node
                    .arguments()
                    .next()
                    .is_some_and(|first| first.syntax() == simple_arg.syntax())
                && let Some(call_expr) = args_node.syntax().parent().and_then(ast::CallExpr::cast)
                && let Some(ast::Expression::Dot(dot_expr)) = call_expr.callee()
                && dot_expr
                    .field()
                    .and_then(|f| f.name())
                    .is_some_and(|tok| matches!(tok.text(), "get" | "pop" | "setdefault"))
            {
                return Some(StringContext::DictKey {
                    file_id,
                    lhs: dot_expr.expr()?,
                });
            }
            if let Some(bin_expr) = ast::BinaryExpr::cast(parent_node)
                && bin_expr
                    .lhs()
                    .is_some_and(|lhs| lhs == ast::Expression::Literal(expr.clone()))
                && bin_expr
                    .binary_op_info()
                    .is_some_and(|(_, op)| matches!(op, ast::BinaryOp::MemberOp(_)))
            {
                return Some(StringContext::DictKey {
                    file_id,
                    lhs: bin_expr.rhs()?,
                });
            }
        }

        if db
            .get_file(file_id)
            .is_some_and(|f| f.api_context(db) == APIContext::Module)
            && let Some(kind) = bzlmod::classify_module_string(root, &expr, text.clone())
        {
            return Some(match kind {
                bzlmod::ModuleStringKind::BazelDepName { text } => StringContext::ModuleName {
                    text,
                    prefer_declared: false,
                    declared_modules: Vec::new(),
                },
                bzlmod::ModuleStringKind::OverrideModuleName { text } => {
                    StringContext::ModuleName {
                        text,
                        prefer_declared: true,
                        declared_modules: bzlmod::extract_declared_module_names(root),
                    }
                }
                bzlmod::ModuleStringKind::ModuleVersion { module_name, text } => {
                    StringContext::ModuleVersion { module_name, text }
                }
                bzlmod::ModuleStringKind::ExtensionBzlFile { is_include, text } => {
                    StringContext::ModuleFileLabel {
                        file_id,
                        is_include,
                        visible_repos: bzlmod::extract_visible_repos(root),
                        text,
                    }
                }
                bzlmod::ModuleStringKind::ExtensionSymbolName {
                    bzl_file,
                    is_repo_rule,
                    text,
                } => StringContext::ModuleExtensionSymbol {
                    file_id,
                    bzl_file,
                    is_repo_rule,
                    text,
                },
                bzlmod::ModuleStringKind::UseRepoName {
                    directive,
                    proxy_name,
                    bzl_file,
                    ext_name,
                    is_kw_value,
                    already_imported,
                    text,
                } => StringContext::UseRepoName {
                    directive,
                    tag_declared_repos: bzlmod::extract_tag_declared_repos(root, &proxy_name)
                        .into_iter()
                        .map(|(name, _)| name)
                        .collect(),
                    bzl_file,
                    ext_name,
                    is_kw_value,
                    already_imported,
                    visible_repos: bzlmod::extract_visible_repos(root),
                    text,
                },
                bzlmod::ModuleStringKind::ToolchainOrPlatformLabel { text } => {
                    StringContext::ModuleToolchainLabel {
                        file_id,
                        visible_repos: bzlmod::extract_visible_repos(root),
                        text,
                    }
                }
            });
        }

        // Check if the current text is potentially a label.
        let value = text.value()?;
        if value.starts_with("//") || value.starts_with(':') {
            return Some(StringContext::Label {
                file_id,
                text: value,
            });
        }

        // In BUILD files, offer package-relative file completions for file-accepting attrs.
        if !value.starts_with('@')
            && db
                .get_file(file_id)
                .is_some_and(|f| f.api_context(db) == APIContext::Build)
        {
            let enclosing_kw = expr
                .syntax()
                .ancestors()
                .find_map(ast::KeywordArgument::cast)
                .and_then(|kw| {
                    kw.name()
                        .and_then(|n| n.name())
                        .map(|t| t.text().to_string())
                });
            let is_non_file_attr = enclosing_kw
                .as_deref()
                .is_some_and(|kw| NON_FILE_BUILD_ATTRS.contains(&kw));
            if !is_non_file_attr {
                return Some(StringContext::PackageFile { file_id, text });
            }
        }
    }

    None
}

impl CompletionContext {
    fn new(
        db: &dyn Db,
        FilePosition { file_id, pos }: FilePosition,
        trigger_character: Option<String>,
    ) -> Option<Self> {
        if matches!(trigger_character.as_deref(), Some("-" | "=" | "%")) {
            return None;
        }
        // Reparse the file with a dummy identifier inserted at the current offset.
        let sema = Semantics::new(db);
        let file = db.get_file(file_id)?;
        let parse = sema.parse(file);

        if let Some(cx) = maybe_str_context(db, file_id, &parse.syntax(db), pos) {
            return Some(Self {
                analysis: CompletionAnalysis::String(cx),
            });
        }

        if matches!(trigger_character.as_deref(), Some("/" | "@")) {
            return None;
        }

        let mut text = parse.syntax(db).text().to_string();
        let insert_pos: usize = pos.into();
        if insert_pos > text.len() {
            return None;
        }
        text.insert_str(insert_pos, COMPLETION_MARKER);
        let modified_parse = parse_module(&text, &mut |_| {});

        // Find the node in the modified parse tree corresponding to the original node.
        let parent = modified_parse
            .syntax()
            .token_at_offset(pos)
            .right_biased()?
            .parent()?;

        let analysis = if let Some(name_ref) = ast::NameRef::cast(parent.clone()) {
            // TODO(withered-magic): There's probably a better way to traverse up the tree.
            let args = name_ref
                .syntax()
                .parent()
                .and_then(ast::SimpleArgument::cast)
                .and_then(|arg| arg.syntax().parent())
                .and_then(ast::Arguments::cast);

            let keyword_args = args.as_ref().map_or_else(Vec::new, |args| {
                args.arguments()
                    .filter_map(|arg| match arg {
                        ast::Argument::Keyword(kwarg) => kwarg
                            .name()
                            .and_then(|name| name.name())
                            .map(|name| name.text().to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            });

            let (params, extra_kwarg_keys) = args
                .and_then(|arg| arg.syntax().parent())
                .and_then(ast::CallExpr::cast)
                .and_then(|expr| expr.callee())
                .and_then(|expr| sema.type_of_expr(file, &expr))
                .map_or_else(
                    || (Vec::new(), Vec::new()),
                    |ty| {
                        let mut seen: HashSet<String> = keyword_args.iter().cloned().collect();
                        let direct_params = ty.params(db);
                        let mut params = Vec::new();
                        let mut kwarg_param_tys = Vec::new();
                        for (param, param_ty) in direct_params {
                            if param.is_kwargs_dict(db) {
                                kwarg_param_tys.push(param_ty);
                                continue;
                            }
                            if let Some(name) = param.name(db)
                                && !name.is_missing()
                                && seen.insert(name.as_str().to_string())
                            {
                                params.push((param, param_ty));
                            }
                        }
                        for (param, param_ty) in ty.forwarded_kwargs_params(db) {
                            if let Some(name) = param.name(db)
                                && !name.is_missing()
                                && seen.insert(name.as_str().to_string())
                            {
                                params.push((param, param_ty));
                            }
                        }
                        let mut extra_kwarg_keys = Vec::new();
                        for kw_ty in kwarg_param_tys {
                            if let Some(keys) = kw_ty.known_keys_with_tys(db) {
                                for (key, val_ty) in keys {
                                    if seen.insert(key.clone()) {
                                        extra_kwarg_keys.push((key, val_ty));
                                    }
                                }
                            }
                        }
                        (params, extra_kwarg_keys)
                    },
                );

            let scope = sema.scope_for_offset(file, pos);

            let (is_in_def, is_in_for, is_loop_variable) =
                parent.ancestors().map(|node| node.kind()).fold(
                    (false, false, false),
                    |(is_in_def, is_in_for, is_loop_variable), kind| {
                        (
                            is_in_def || kind == DEF_STMT,
                            (is_in_for || (kind == FOR_STMT && !is_in_def)),
                            (is_loop_variable || kind == LOOP_VARIABLES),
                        )
                    },
                );

            let is_lone_expr = parent
                .parent()
                .is_none_or(|node| matches!(node.kind(), MODULE | SUITE));
            let extension_proxy_bindings = if file.api_context(db) == APIContext::Module {
                let is_proxy_arg = name_ref
                    .syntax()
                    .parent()
                    .and_then(|arg_node| {
                        if let Some(simple) = ast::SimpleArgument::cast(arg_node.clone()) {
                            let args = simple.syntax().parent().and_then(ast::Arguments::cast)?;
                            let first = args.arguments().next()?;
                            if first.syntax() != simple.syntax() {
                                return None;
                            }
                            args.syntax().parent().and_then(ast::CallExpr::cast)
                        } else if let Some(kw) = ast::KeywordArgument::cast(arg_node) {
                            if kw
                                .name()
                                .and_then(|n| n.name())
                                .is_none_or(|n| n.text() != "extension_proxy")
                            {
                                return None;
                            }
                            kw.syntax()
                                .parent()
                                .and_then(ast::Arguments::cast)
                                .and_then(|a| a.syntax().parent())
                                .and_then(ast::CallExpr::cast)
                        } else {
                            None
                        }
                    })
                    .and_then(|call| match call.callee()? {
                        ast::Expression::Name(n) => Some(n.name()?.text().to_string()),
                        _ => None,
                    })
                    .is_some_and(|callee| {
                        matches!(
                            callee.as_str(),
                            "use_repo" | "override_repo" | "inject_repo"
                        )
                    });
                is_proxy_arg.then(|| bzlmod::extract_use_extension_bindings(&parse.syntax(db)))
            } else {
                None
            };
            CompletionAnalysis::NameRef(NameRefContext {
                names: scope.names().collect(),
                params,
                extra_kwarg_keys,
                is_in_def,
                is_in_for,
                is_lone_expr,
                is_loop_variable,
                extension_proxy_bindings,
            })
        } else if let Some(name) = ast::Name::cast(parent.clone()) {
            let parent = name.syntax().parent()?;
            CompletionAnalysis::Name(if let Some(expr) = ast::DotExpr::cast(parent) {
                NameContext::Dot {
                    receiver_ty: sema.type_of_expr(file, &expr.expr()?)?,
                }
            } else {
                NameContext::Def
            })
        } else if ast::PathType::cast(parent.clone()).is_some()
            || ast::PathSegment::cast(parent).is_some()
        {
            CompletionAnalysis::Type { file_id, pos }
        } else {
            return None;
        };

        if trigger_character.as_deref() == Some(":")
            && !matches!(analysis, CompletionAnalysis::Type { .. })
        {
            return None;
        }

        Some(Self { analysis })
    }
}

fn strip_last_package_or_target(label: &str) -> &str {
    if let Some(index) = label.rfind([':', '/']) {
        &label[..=index]
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use expect_test::Expect;
    use expect_test::expect;
    use pesto_hir::Db;

    use crate::Analysis;
    use crate::CompletionItemKind;
    use crate::FilePosition;
    use crate::completions::CompletionRelevance;

    fn check_completions(fixture: &str, expect: Expect) {
        check_completions_with_options(fixture, false, expect);
    }

    fn check_completions_with_options(
        fixture: &str,
        include_builtins_and_keywords: bool,
        expect: Expect,
    ) {
        let (mut analysis, fixture) = Analysis::from_single_file_fixture(fixture);
        analysis.db.set_all_workspace_targets(
            [
                "//:foo",
                "//:bar",
                "//bar:bar",
                "//foo:foo",
                "//foo/bar:bar",
                "//foo/bar:baz",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        );

        let completions = analysis
            .snapshot()
            .completions(
                fixture
                    .cursor_pos
                    .map(|(file_id, pos)| FilePosition { file_id, pos })
                    .unwrap(),
                Some(String::new()),
                false,
            )
            .unwrap()
            .unwrap();

        let mut completions = completions
            .into_iter()
            .filter(|item| {
                include_builtins_and_keywords
                    || (item.relevance != CompletionRelevance::Builtin
                        && item.kind != CompletionItemKind::Keyword)
            })
            .collect::<Vec<_>>();
        completions.sort_by(|item1, item2| item1.label.cmp(&item2.label));

        let expected = completions
            .into_iter()
            .fold(String::new(), |mut acc, item| {
                writeln!(acc, "{item:?}").unwrap();
                acc
            });

        expect.assert_eq(&expected);
    }

    #[test]
    fn test_empty() {
        check_completions_with_options(
            r#"
$0
"#,
            true,
            expect![[r#"
                CompletionItem { label: "False", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "None", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "True", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "abs", kind: Function, mode: None, filter_text: None, detail: Some("def abs(x0: Any) -> Any"), documentation: Some("`abs(x)` takes either an integer or a float, and returns the absolute value of that number (a non-negative number with the same magnitude).  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "all", kind: Function, mode: None, filter_text: None, detail: Some("def all(x0: Any) -> bool"), documentation: Some("`all(x)` returns `False` if any element of the iterable sequence x is false. If the iterable is empty, it returns `True`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "any", kind: Function, mode: None, filter_text: None, detail: Some("def any(x0: Any) -> bool"), documentation: Some("`any(x)` returns `True` if any element of the iterable sequence x is true. If the iterable is empty, it returns `False`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "attr", kind: Module, mode: None, filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: Builtin }
                CompletionItem { label: "bool", kind: Function, mode: None, filter_text: None, detail: Some("def bool(x0: Any = None) -> bool"), documentation: Some("`bool(x)` interprets `x` as a Boolean value---`True` or `False`. With no argument, `bool()` returns `False`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "bytes", kind: Function, mode: None, filter_text: None, detail: Some("def bytes(x0: Any) -> bytes"), documentation: Some("`bytes(x)` converts its argument to a `bytes`.  \n  \nIf x is a `bytes`, the result is `x`.  \n&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a string, the result is a `bytes` whose elements are the UTF-8 encoding of the string. Each element of the string that is not part of a valid encoding of a code point is replaced by the UTF-8 encoding of the replacement character, U+FFFD.  \n&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is an iterable sequence of int values, the result is a `bytes` whose elements are those integers. It is an error if any element is not in the range 0-255.  \n  \n```python  \nbytes(\"hello 😃\")\t\t# b\"hello 😃\"  \nbytes(b\"hello 😃\")\t\t# b\"hello 😃\"  \nbytes(\"hello 😃\"[:-1])          # b\"hello ���\"  \nbytes([65, 66, 67])\t\t# b\"ABC\"  \nbytes(65)\t\t\t# error: got int, want string, bytes, or iterable of int  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "def", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "dict", kind: Function, mode: None, filter_text: None, detail: Some("def dict(x0: dict[Unknown, Unknown] | Iterable[Iterable[Any]] = None, **kwargs) -> dict[Unknown, Unknown]"), documentation: Some("`dict` creates a dictionary.  It accepts up to one positional  \nargument, which is interpreted as an iterable of two-element  \nsequences (pairs), each specifying a key/value pair in  \nthe resulting dictionary.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n`dict` also accepts any number of keyword arguments, each of which  \nspecifies a key/value pair in the resulting dictionary;  \neach keyword is treated as a string.  \n  \n```python  \ndict()                          # {}, empty dictionary  \ndict([(1, 2), (3, 4)])          # {1: 2, 3: 4}  \ndict([(1, 2), [\"a\", \"b\"]])      # {1: 2, \"a\": \"b\"}  \ndict(one=1, two=2)              # {\"one\": 1, \"two\", 1}  \ndict([(1, 2)], x=3)             # {1: 2, \"x\": 3}  \n```  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nWith no arguments, `dict()` returns a new empty dictionary.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n`dict(x)` where x is a dictionary returns a new copy of x.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "dir", kind: Function, mode: None, filter_text: None, detail: Some("def dir(x0: Any) -> list[string]"), documentation: Some("`dir(x)` returns a new sorted list of the names of the attributes (fields and methods) of its operand.  \nThe attributes of a value `x` are the names `f` such that `x.f` is a valid expression.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nFor example,  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \ndir(\"hello\")                    # ['capitalize', 'count', ...], the methods of a string  \n```  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nSeveral types known to the interpreter, such as list, string, and dict, have methods, but none have fields.  \nHowever, an application may define types with fields that may be read or set by statements such as these:  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```text  \ny = x.f  \nx.f = y  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "enumerate", kind: Function, mode: None, filter_text: None, detail: Some("def enumerate(x0: Any) -> list[tuple[int, Any]]"), documentation: Some("`enumerate(x)` returns a list of (index, value) pairs, each containing  \nsuccessive values of the iterable sequence xand the index of the value  \nwithin the sequence.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe optional second parameter, `start`, specifies an integer value to  \nadd to each index.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nenumerate([\"zero\", \"one\", \"two\"])               # [(0, \"zero\"), (1, \"one\"), (2, \"two\")]  \nenumerate([\"one\", \"two\"], 1)                    # [(1, \"one\"), (2, \"two\")]  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "fail", kind: Function, mode: None, filter_text: None, detail: Some("def fail(msg: string = None, attr: string = None, sep: Literal[\" \"] = None, *args: Any) -> Never"), documentation: Some("The `fail(*args)` function causes execution to fail  \nwith an error message that includes the string forms of the argument values.  \nThe precise formatting depends on the implementation.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nfail(\"oops\")\t\t\t# \"fail: oops\"  \nfail(\"oops\", 1, False)\t\t# \"fail: oops 1 False\"  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "float", kind: Function, mode: None, filter_text: None, detail: Some("def float(x0: Any) -> float"), documentation: Some("`float(x)` interprets its argument as a floating-point number.  \n  \nIf x is a `float`, the result is x.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is an `int`, the result is the floating-point value nearest x.  \nThe call fails if x is too large to represent as a finite `float`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a `bool`, the result is `1.0` for `True` and `0.0` for `False`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a string, the string is interpreted as a floating-point literal.  \nThe function also recognizes the names `Inf` (or `Infinity`) and `NaN`,  \noptionally preceded by a `+` or `-` sign.  \nThese construct the IEEE 754 non-finite values.  \nLetter case is not significant.  \nThe call fails if the literal denotes a value too large to represent as  \na finite `float`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nWith no argument, `float()` returns `0.0`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "for", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "getattr", kind: Function, mode: None, filter_text: None, detail: Some("def getattr(x0: Any, x1: string, x2: Any = None) -> Any"), documentation: Some("`getattr(x, name[, default])` returns the value of the attribute (field or method) of x named `name`  \nif it exists. If not, it either returns `default` (if specified) or raises an error.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n`getattr(x, \"f\")` is equivalent to `x.f`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \ngetattr(\"banana\", \"split\")(\"a\")\t       \t\t# [\"b\", \"n\", \"n\", \"\"], equivalent to \"banana\".split(\"a\")  \ngetattr(\"banana\", \"myattr\", \"mydefault\")\t# \"mydefault\"  \n```  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe three-argument form `getattr(x, name, default)` returns the  \nprovided `default` value instead of failing.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "hasattr", kind: Function, mode: None, filter_text: None, detail: Some("def hasattr(x0: Any, x1: string) -> bool"), documentation: Some("`hasattr(x, name)` reports whether x has an attribute (field or method) named `name`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "hash", kind: Function, mode: None, filter_text: None, detail: Some("def hash(x0: Any) -> int"), documentation: Some("`hash(x)` returns an integer hash of a string or bytes x  \nsuch that two equal values have the same hash.  \nIn other words `x == y` implies `hash(x) == hash(y)`.  \nAny other type of argument in an error, even if it is suitable as the key of a dict.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIn the interests of reproducibility of Starlark program behavior over time and  \nacross implementations, the specific hash function for bytes is 32-bit FNV-1a,  \nand the hash function for strings is the same as that implemented by  \n[java.lang.String.hashCode](https://docs.oracle.com/javase/7/docs/api/java/lang/String.html#hashCode),  \na simple polynomial accumulator over the UTF-16 transcoding of the string:  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \ns[0]*31^(n-1) + s[1]*31^(n-2) + ... + s[n-1]  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "if", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "int", kind: Function, mode: None, filter_text: None, detail: Some("def int(x0: Any, x1: int = None) -> int"), documentation: Some("`int(x[, base])` interprets its argument as an integer.  \n  \nIf `x` is an `int`, the result is `x`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a `float`, the result is the integer value nearest to x,  \ntruncating towards zero. It is an error if x is not finite (`NaN`  \nor infinity).  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a `bool`, the result is 0 for `False` or 1 for `True`.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf x is a string, it is interpreted as a sequence of digits in the  \nspecified base, decimal by default.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nIf `base` is zero, x is interpreted like an integer literal,  \nthe base being inferred from an optional base prefix such as  \n`0b`, `0o`, or `0x` preceding the first digit.  \n  \nWhen a nonzero `base` is provided explicitly,  \nits value must be between 2 and 36.  \nThe letters `a-z` represent the digits 11 through 35.  \nA matching base prefix is also permitted, and has no effect.  \n  \nIrrespective of base, the string may start with an optional `+` or `-`,  \nindicating the sign of the result.  \n  \n```python  \nint(\"21\")          # 21  \nint(\"1234\", 16)    # 4660  \nint(\"0x1234\", 16)  # 4660  \nint(\"0x1234\", 0)   # 4660  \nint(\"0b0\", 16)     # 176  \nint(\"0b111\", 0)    # 7  \nint(\"0x1234\")      # error (invalid base 10 number)  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "lambda", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "len", kind: Function, mode: None, filter_text: None, detail: Some("def len(x0: Any) -> int"), documentation: Some("`len(x)` returns the number of elements in its argument.  \n  \nIt is a dynamic error if its argument is not a sequence.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "licenses", kind: Function, mode: None, filter_text: None, detail: Some("def licenses(license_types: list[string]) -> None"), documentation: Some("`licenses()` specifies the default license type (or types) of the build rules in a `BUILD` file. The `licenses()` directive should appear close to the beginning of the `BUILD` file, before any build rules, as it sets the `BUILD`-file scope default for build rule license types.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "list", kind: Function, mode: None, filter_text: None, detail: Some("def list(x0: Any = None) -> list[Any]"), documentation: Some("`list` constructs a list.  \n  \n`list(x)` returns a new list containing the elements of the iterable sequence x.  \n&nbsp;&nbsp;&nbsp;&nbsp;  \nWith no argument, `list()` returns a new empty list.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "load", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "max", kind: Function, mode: None, filter_text: None, detail: Some("def max(*args: Any, key: Any = None) -> Any"), documentation: Some("`max(x)` returns the greatest element in the iterable sequence x.  \n  \nIt is an error if any element does not support ordered comparison,  \nor if the sequence is empty.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe optional named parameter `key` specifies a function to be applied  \nto each element prior to comparison.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nmax([3, 1, 4, 1, 5, 9])                         # 9  \nmax(\"two\", \"three\", \"four\")                     # \"two\", the lexicographically greatest  \nmax(\"two\", \"three\", \"four\", key=len)            # \"three\", the longest  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "min", kind: Function, mode: None, filter_text: None, detail: Some("def min(*args: Any, key: Any = None) -> Any"), documentation: Some("`min(x)` returns the least element in the iterable sequence x.  \n  \nIt is an error if any element does not support ordered comparison,  \nor if the sequence is empty.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \nThe optional named parameter `key` specifies a function to be applied  \nto each element prior to comparison.  \n&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;  \n```python  \nmin([3, 1, 4, 1, 5, 9])                         # 1  \nmin(\"two\", \"three\", \"four\")                     # \"four\", the lexicographically least  \nmin(\"two\", \"three\", \"four\", key=len)            # \"two\", the shortest  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "module_extension", kind: Function, mode: None, filter_text: None, detail: Some("def module_extension(implementation: Unknown, tag_classes: Unknown = {}, doc: string | None = None, environ: Sequence[string] = [], os_dependent: bool = False, arch_dependent: bool = False) -> Unknown"), documentation: Some("Creates a new module extension. Store it in a global value, so that it can be exported and used in a MODULE.bazel file with `use_extension`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "package", kind: Function, mode: None, filter_text: None, detail: Some("def package(default_applicable_licenses: list[Label] = [], default_visibility: list[Label] = [], default_deprecation: string = \"\", default_package_metadata: list[Label], default_testonly: bool = False, features: list[string] = []) -> None"), documentation: Some("This function declares metadata that applies to every rule in the package. It is used at most once within a package (BUILD file).  \n  \nFor the counterpart that declares metadata applying to every rule in the whole repository, use the `repo()` function in the `REPO.bazel` file at the root of your repo. The `repo()` function takes exactly the same arguments as `package()`.  \n  \nThe package() function should be called right after all the load() statements at the top of the file, before any rule.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "pass", kind: Keyword, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "print", kind: Function, mode: None, filter_text: None, detail: Some("def print(*args: Any, sep: string = None) -> None"), documentation: Some("`print(*args, sep=\" \")` prints its arguments, followed by a newline.  \nArguments are formatted as if by `str(x)` and separated with a space,  \nunless an alternative separator is specified by a `sep` named argument.  \n  \nExample:  \n  \n```python  \nprint(1, \"hi\", x=3)                             # \"1 hi x=3\\n\"  \nprint(\"hello\", \"world\")                         # \"hello world\\n\"  \nprint(\"hello\", \"world\", sep=\", \")               # \"hello, world\\n\"  \n```  \n  \nTypically the formatted string is printed to the standard error file,  \nbut the exact behavior is a property of the Starlark thread and is  \ndetermined by the host application.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "provider", kind: Function, mode: None, filter_text: None, detail: Some("def provider(*args, **kwargs) -> Unknown"), documentation: Some("See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "range", kind: Function, mode: None, filter_text: None, detail: Some("def range(x0: int, x1: int = None, x2: int = None) -> range"), documentation: Some("`range` returns an immutable sequence of integers defined by the specified interval and stride.  \n  \n```python  \nrange(stop)                             # equivalent to range(0, stop)  \nrange(start, stop)                      # equivalent to range(start, stop, 1)  \nrange(start, stop, step)  \n```  \n  \n`range` requires between one and three integer arguments.  \nWith one argument, `range(stop)` returns the ascending sequence of non-negative integers less than `stop`.  \nWith two arguments, `range(start, stop)` returns only integers not less than `start`.  \n  \nWith three arguments, `range(start, stop, step)` returns integers  \nformed by successively adding `step` to `start` until the value meets or passes `stop`.  \nA call to `range` fails if the value of `step` is zero.  \n  \nA call to `range` does not materialize the entire sequence, but  \nreturns a fixed-size value of type `\"range\"` that represents the  \nparameters that define the sequence.  \nThe `range` value is iterable and may be indexed efficiently.  \n  \n```python  \nlist(range(10))                         # [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]  \nlist(range(3, 10))                      # [3, 4, 5, 6, 7, 8, 9]  \nlist(range(3, 10, 2))                   # [3, 5, 7, 9]  \nlist(range(10, 3, -2))                  # [10, 8, 6, 4]  \n```  \n  \nThe `len` function applied to a `range` value returns its length.  \nThe truth value of a `range` value is `True` if its length is non-zero.  \n  \nRange values are comparable: two `range` values compare equal if they  \ndenote the same sequence of integers, even if they were created using  \ndifferent parameters.  \n  \nRange values are not hashable.  <!-- should they be? -->  \n  \nThe `str` function applied to a `range` value yields a string of the  \nform `range(10)`, `range(1, 10)`, or `range(1, 10, 2)`.  \n  \nThe `x in y` operator, where `y` is a range, reports whether `x` is equal to  \nsome member of the sequence `y`; the operation fails unless `x` is a  \nnumber.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "repository_rule", kind: Function, mode: None, filter_text: None, detail: Some("def repository_rule(implementation: Unknown, attrs: dict[string, Unknown] | None = None, local: bool = None, environ: Sequence[string] = [], configure: bool = False, remotable: bool = False, doc: string | None = None) -> callable"), documentation: Some("Creates a new repository rule. Store it in a global value, so that it can be loaded and called from a `module extension` implementation function, or used by `use_repo_rule`.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "repr", kind: Function, mode: None, filter_text: None, detail: Some("def repr(x0: Any) -> string"), documentation: Some("`repr(x)` formats its argument as a string.  \n  \nAll strings in the result are double-quoted.  \n  \n```python  \nrepr(1)                 # '1'  \nrepr(\"x\")               # '\"x\"'  \nrepr([1, \"x\"])          # '[1, \"x\"]'  \n```  \n  \nWhen applied to a string containing valid text,  \n`repr` returns a string literal that denotes that string.  \nWhen applied to a string containing an invalid UTF-K sequence,  \n`repr` uses `\\x` and `\\u` escapes with out-of-range values to indicate  \nthe invalid elements; the result is not a valid literal.  \n  \n```python  \nrepr(\"🙂\"[:1])\t\t# \"\\xf0\" (UTF-8) or \"\\ud83d\" (UTF-16)  \n\"\\xf0\"                  # error: non-ASCII hex escape  \n\"\\ud83d\"                # error: invalid Unicode code point U+D83D  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "reversed", kind: Function, mode: None, filter_text: None, detail: Some("def reversed(x0: Any) -> list[Any]"), documentation: Some("`reversed(x)` returns a new list containing the elements of the iterable sequence x in reverse order.  \n  \n```python  \nreversed(range(5))                              # [4, 3, 2, 1, 0]  \nreversed({\"one\": 1, \"two\": 2}.keys())           # [\"two\", \"one\"]  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "rule", kind: Function, mode: None, filter_text: None, detail: Some("def rule(*args, **kwargs) -> Unknown"), documentation: Some("See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "sorted", kind: Function, mode: None, filter_text: None, detail: Some("def sorted(x0: Any, reverse: bool = None, key: Any = None) -> list[Any]"), documentation: Some("`sorted(x)` returns a new list containing the elements of the iterable sequence x,  \nin sorted order.  The sort algorithm is stable.  \n  \nThe optional named boolean parameter `reverse`, if true, causes `sorted` to  \nreturn results in reverse sorted order.  \n  \nThe optional named parameter `key` specifies a function of one  \nargument to apply to obtain the value's sort key.  \nThe default behavior is the identity function.  \nThe `key` function is called exactly once per element of the sequence, in order,  \neven for a single-element list.  \n  \n```python  \nsorted([3, 1, 4, 1, 5, 9])                                 # [1, 1, 3, 4, 5, 9]  \nsorted([3, 1, 4, 1, 5, 9], reverse=True)                   # [9, 5, 4, 3, 1, 1]  \n  \nsorted([\"two\", \"three\", \"four\"], key=len)                  # [\"two\", \"four\", \"three\"], shortest to longest  \nsorted([\"two\", \"three\", \"four\"], key=len, reverse=True)    # [\"three\", \"four\", \"two\"], longest to shortest  \n```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "str", kind: Function, mode: None, filter_text: None, detail: Some("def str(x0: Any) -> string"), documentation: Some("`str(x)` formats its argument as a string.  \n  \nIf x is a string, the result is x (without quotation).  \nAll other strings, such as elements of a list of strings, are double-quoted.  \n  \n```python  \nstr(1)                          # '1'  \nstr(\"x\")                        # 'x'  \nstr([1, \"x\"])                   # '[1, \"x\"]'  \nstr(0.0)                        # '0.0'        (formatted as if by \"%g\")  \nstr(b\"abc\")                     # 'abc'  \n```  \n  \nThe string form of a bytes value is the UTF-K decoding of the bytes.  \nEach byte that is not part of a valid encoding is replaced by the  \nUTF-K encoding of the replacement character, U+FFFD.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "struct", kind: Function, mode: None, filter_text: None, detail: Some("def struct(*args, **kwargs) -> Unknown"), documentation: Some("See the [Bazel Build Encyclopedia](https://bazel.build/reference/be/overview) for more details.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "tag_class", kind: Function, mode: None, filter_text: None, detail: Some("def tag_class(attrs: dict[string, Unknown] = {}, doc: string | None = None) -> tag_class"), documentation: Some("Creates a new `tag_class` object, which defines an attribute schema for a class of tags, which are data objects usable by a module extension.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "tuple", kind: Function, mode: None, filter_text: None, detail: Some("def tuple(x0: Any = None) -> Any"), documentation: Some("`tuple(x)` returns a tuple containing the elements of the iterable x.  \n  \nWith no arguments, `tuple()` returns the empty tuple.  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "type", kind: Function, mode: None, filter_text: None, detail: Some("def type(x0: Any) -> string"), documentation: Some("`type(x)` returns a string describing the type of its operand.  \n  \n```python  \ntype(None)              # \"NoneType\"  \ntype(0)                 # \"int\"  \ntype(0.0)               # \"float\"  \n&nbsp;&nbsp;&nbsp;&nbsp;```  "), is_snippet: false, relevance: Builtin }
                CompletionItem { label: "zip", kind: Function, mode: None, filter_text: None, detail: Some("def zip(*args: Any) -> list[Any]"), documentation: Some("`zip()` returns a new list of n-tuples formed from corresponding  \nelements of each of the n iterable sequences provided as arguments to  \n`zip`.  That is, the first tuple contains the first element of each of  \nthe sequences, the second element contains the second element of each  \nof the sequences, and so on.  The result list is only as long as the  \nshortest of the input sequences.  \n  \n```python  \nzip()                                   # []  \nzip(range(5))                           # [(0,), (1,), (2,), (3,), (4,)]  \nzip(range(10), [\"a\", \"b\", \"c\"])         # [(0, \"a\"), (1, \"b\"), (2, \"c\")]  \n```  "), is_snippet: false, relevance: Builtin }
            "#]],
        );
    }

    #[test]
    fn test_parameters() {
        check_completions(
            r#"
abc = 1
def foo(x, y):
    pass
    x + $0
"#,
            expect![[r#"
                CompletionItem { label: "abc", kind: Variable, mode: None, filter_text: None, detail: Some("Literal[1]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Function, mode: None, filter_text: None, detail: Some("def foo(x, y) -> None"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "x", kind: Variable, mode: None, filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "y", kind: Variable, mode: None, filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_arguments() {
        check_completions(
            r#"
def foo(x, y):
    pass

foo(
    $0
)
"#,
            expect![[r#"
                CompletionItem { label: "foo", kind: Function, mode: None, filter_text: None, detail: Some("def foo(x, y) -> None"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "x=", kind: Variable, mode: Some(InsertText("x = ")), filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: Parameter }
                CompletionItem { label: "y=", kind: Variable, mode: Some(InsertText("y = ")), filter_text: None, detail: Some("Unknown"), documentation: None, is_snippet: false, relevance: Parameter }
            "#]],
        );
    }

    #[test]
    fn test_variables() {
        check_completions(
            r#"
x = 1
y = 2
$0
"#,
            expect![[r#"
                CompletionItem { label: "x", kind: Variable, mode: None, filter_text: None, detail: Some("Literal[1]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "y", kind: Variable, mode: None, filter_text: None, detail: Some("Literal[2]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_fields() {
        check_completions(
            r#"
foo = struct(x = 1, y = 2)
foo.$0
"#,
            expect![[r#"
                CompletionItem { label: "x", kind: Field, mode: None, filter_text: None, detail: Some("Literal[1]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "y", kind: Field, mode: None, filter_text: None, detail: Some("Literal[2]"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_dict_keys() {
        check_completions(
            r#"
d = {"a": 1, "b": 2}
d["$0"]
"#,
            expect![[r#"
                CompletionItem { label: "a", kind: Constant, mode: None, filter_text: None, detail: Some("int"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "b", kind: Constant, mode: None, filter_text: None, detail: Some("int"), documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_1() {
        check_completions(
            r#"
label = "//$0"
"#,
            expect![[r#"
                CompletionItem { label: "bar", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_2() {
        check_completions(
            r#"
label = "//fo$0"
"#,
            expect![[r#"
                CompletionItem { label: "bar", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_3() {
        check_completions(
            r#"
label = "//:$0"
"#,
            expect![[r#"
                CompletionItem { label: "bar", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_4() {
        check_completions(
            r#"
label = "//:f$0"
"#,
            expect![[r#"
                CompletionItem { label: "bar", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "foo", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_5() {
        check_completions(
            r#"
label = "//foo:$0"
"#,
            expect![[r#"
                CompletionItem { label: "foo", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_6() {
        check_completions(
            r#"
label = "//foo/$0"
"#,
            expect![[r#"
                CompletionItem { label: "bar", kind: Folder, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_label_completions_7() {
        check_completions(
            r#"
label = "//foo/bar:b$0"
"#,
            expect![[r#"
                CompletionItem { label: "bar", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
                CompletionItem { label: "baz", kind: Field, mode: None, filter_text: None, detail: None, documentation: None, is_snippet: false, relevance: VariableOrKeyword }
            "#]],
        );
    }

    #[test]
    fn test_indexed_label_completions() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "//pkg:BUILD.bazel",
            "rust_library(name = \"indexed_lib\")\n",
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        fixture.add_file_with_options(
            &mut analysis.db,
            "//app:BUILD.bazel",
            "rust_binary(name = \"app\", deps = [\"//pkg:$0\"])\n",
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let items = analysis
            .snapshot()
            .completions(pos, Some(":".to_string()), false)
            .unwrap()
            .unwrap();
        assert!(items.iter().any(|i| i.label == "indexed_lib"));
    }

    #[test]
    fn test_rule_snippet_completion() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file(
            &mut analysis.db,
            "main.bzl",
            r#"
def _impl(ctx):
    pass

my_rule = rule(
    implementation = _impl,
    attrs = {
        "src": attr.string(mandatory = True),
    },
)

my_r$0
"#,
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let pos = fixture
            .cursor_pos
            .map(|(file_id, pos)| FilePosition { file_id, pos })
            .unwrap();
        let items = analysis
            .snapshot()
            .completions(pos, None, true)
            .unwrap()
            .unwrap();
        let item = items
            .iter()
            .find(|i| i.label == "my_rule")
            .expect("expected my_rule completion");
        assert!(item.is_snippet);
    }

    #[test]
    fn test_module_bazel_completions() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use pesto_bazel::bzlmod::ModuleMetadata;
        use pesto_bazel::bzlmod::ResolvedModuleVersion;

        let (mut analysis, loader) = Analysis::new_for_test();
        analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
            modules: vec!["bazel_skylib".to_string(), "rules_rust".to_string()],
            metadata: HashMap::from([(
                "rules_rust".to_string(),
                ModuleMetadata {
                    name: "rules_rust".to_string(),
                    homepage: Some("https://github.com/bazelbuild/rules_rust".to_string()),
                    repository: vec!["github:bazelbuild/rules_rust".to_string()],
                    versions: vec![
                        "0.76.0".to_string(),
                        "0.75.0".to_string(),
                        "0.74.0".to_string(),
                    ],
                    yanked_versions: HashMap::from([("0.75.0".to_string(), "broken".to_string())]),
                },
            )]),
            resolved: HashMap::from([(
                "rules_rust".to_string(),
                ResolvedModuleVersion {
                    version: "0.76.0".to_string(),
                    is_direct: true,
                    required_by: Vec::new(),
                },
            )]),
            ext_repos: HashMap::from([(
                (
                    "@rules_rust//rust:extensions.bzl".to_string(),
                    "rust".to_string(),
                ),
                vec!["rust_toolchains".to_string()],
            )]),
        }));

        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        let mod_name_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:MODULE.bazel",
            r#"bazel_dep(name = "ru$0", version = "0.74.0")"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_name = fixture.cursor_pos.unwrap().1;
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let name_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: mod_name_id,
                    pos: pos_name,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert!(name_items.iter().any(|i| i.label == "rules_rust"));
        assert!(name_items.iter().any(|i| i.label == "bazel_skylib"));

        let mut fixture2 = pesto_hir::Fixture::new(&mut analysis.db);
        let mod_ver_id = fixture2.add_file_with_options(
            &mut analysis.db,
            "//:ver.MODULE.bazel",
            r#"bazel_dep(name = "rules_rust", version = "0.7$0")"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_ver = fixture2.cursor_pos.unwrap().1;
        loader.add_files_from_fixture(&analysis.db, &fixture2);
        let ver_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: mod_ver_id,
                    pos: pos_ver,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        let v76 = ver_items.iter().find(|i| i.label == "0.76.0").unwrap();
        let v75 = ver_items.iter().find(|i| i.label == "0.75.0").unwrap();
        assert!(v76.detail.as_deref().unwrap().contains("latest"));
        assert!(v76.detail.as_deref().unwrap().contains("resolved"));
        assert!(v75.detail.as_deref().unwrap().contains("yanked"));
        assert!(v76.sort_text() < v75.sort_text());

        let mut fixture3 = pesto_hir::Fixture::new(&mut analysis.db);
        let use_repo_id = fixture3.add_file_with_options(
            &mut analysis.db,
            "//:repo.MODULE.bazel",
            r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(rust, "$0")
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_repo = fixture3.cursor_pos.unwrap().1;
        loader.add_files_from_fixture(&analysis.db, &fixture3);
        let repo_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: use_repo_id,
                    pos: pos_repo,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert!(repo_items.iter().any(|i| i.label == "rust_toolchains"));
    }

    #[test]
    fn test_use_extension_and_use_repo_rich_completions() {
        use std::collections::HashMap;
        use std::sync::Arc;

        let (mut analysis, loader) = Analysis::new_for_test();
        analysis.set_module_registry(Arc::new(crate::FakeModuleRegistry {
            ext_repos: HashMap::from([(
                (
                    "@rules_rust//rust:extensions.bzl".to_string(),
                    "rust".to_string(),
                ),
                vec!["rust_toolchains".to_string(), "rust_host".to_string()],
            )]),
            ..Default::default()
        }));

        let mut fixture = pesto_hir::Fixture::new(&mut analysis.db);
        fixture.add_file_with_options(
            &mut analysis.db,
            "@rules_rust//rust:extensions.bzl",
            r#"
def _impl(ctx):
    pass

my_ext = _impl
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: true,
            },
        );
        let mod_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:empty.MODULE.bazel",
            r#"
bazel_dep(name = "rules_rust", version = "0.76.0")
rust = use_extension("$0", "rust")
rust.toolchain(name = "custom_tc")
use_repo(rust, "rust_toolchains")
register_toolchains("")
"#,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_empty_bzl = fixture.cursor_pos.unwrap().1;
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let bzl_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: mod_id,
                    pos: pos_empty_bzl,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert!(bzl_items.iter().any(|i| i.label == "//"));
        assert!(bzl_items.iter().any(|i| i.label == "@rules_rust//"));

        // Extension symbol completion preserves unknown-typed public symbols.
        let sym_code = r#"rust = use_extension("@rules_rust//rust:extensions.bzl", "")"#;
        let sym_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:sym.MODULE.bazel",
            sym_code,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_sym = pesto_syntax::TextSize::from(sym_code.rfind('"').unwrap() as u32);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let sym_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: sym_id,
                    pos: pos_sym,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert!(sym_items.iter().any(|i| i.label == "my_ext"));

        // use_repo skips already-imported repo and includes tag-declared repo.
        let ur_code = r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
rust.toolchain(name = "custom_tc")
use_repo(rust, "rust_toolchains", "")
"#;
        let ur_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:ur.MODULE.bazel",
            ur_code,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_ur = pesto_syntax::TextSize::from(ur_code.rfind('"').unwrap() as u32);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let ur_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: ur_id,
                    pos: pos_ur,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert!(!ur_items.iter().any(|i| i.label == "rust_toolchains"));
        assert!(ur_items.iter().any(|i| i.label == "rust_host"));
        assert!(ur_items.iter().any(|i| i.label == "custom_tc"));

        // use_repo proxy arg boosts extension proxy variable.
        let proxy_code = r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(r)
"#;
        let proxy_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:proxy.MODULE.bazel",
            proxy_code,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_proxy = pesto_syntax::TextSize::from(proxy_code.rfind(')').unwrap() as u32);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let proxy_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: proxy_id,
                    pos: pos_proxy,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        let rust_item = proxy_items.iter().find(|i| i.label == "rust").unwrap();
        assert!(
            rust_item
                .detail
                .as_deref()
                .unwrap()
                .contains("module_extension_proxy")
        );

        // register_toolchains suggests @repo//:all for visible repos.
        let tc_code = r#"
rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
use_repo(rust, "rust_toolchains")
register_toolchains("")
"#;
        let tc_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:tc.MODULE.bazel",
            tc_code,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Module,
                is_external: false,
            },
        );
        let pos_tc = pesto_syntax::TextSize::from(tc_code.rfind('"').unwrap() as u32);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let tc_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: tc_id,
                    pos: pos_tc,
                },
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert!(tc_items.iter().any(|i| i.label == "@rust_toolchains//:all"));
    }

    #[test]
    fn test_type_comment_and_annotation_completions() {
        let mut analysis = Analysis::new_for_test().0;
        let mut fixture = crate::Fixture::new(&mut analysis.db);
        let code = r#"
MyCustomInfo = provider(fields = ["x"])

def f(a: $0):
    pass
"#;
        let file_id = fixture.add_file_with_options(
            &mut analysis.db,
            "defs.bzl",
            code,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: false,
            },
        );
        let (_, pos) = fixture.cursor_pos.unwrap();
        let items = analysis
            .snapshot()
            .completions(FilePosition { file_id, pos }, Some(":".to_string()), false)
            .unwrap()
            .expect("expected type annotation completions");
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        for expected in ["Optional", "Union", "Any", "None", "depset", "MyCustomInfo"] {
            assert!(
                labels.contains(&expected),
                "missing {expected} in {labels:?}"
            );
        }
    }

    #[test]
    fn test_build_package_file_completions() {
        struct PkgDirLoader(std::path::PathBuf);
        impl crate::FileLoader for PkgDirLoader {
            fn load_file(
                &self,
                _path: &str,
                _from: crate::FileId,
            ) -> anyhow::Result<Option<crate::LoadFileResult>> {
                Ok(None)
            }
            fn resolve_path(
                &self,
                _path: &str,
                _from: crate::FileId,
            ) -> anyhow::Result<Option<pesto_common::ResolvedPath>> {
                Ok(None)
            }
            fn list_load_candidates(
                &self,
                _path: &str,
                _from: crate::FileId,
            ) -> anyhow::Result<Option<Vec<pesto_common::LoadItemCandidate>>> {
                Ok(None)
            }
            fn resolve_build_file(&self, _file_id: crate::FileId) -> Option<String> {
                Some(String::new())
            }
            fn resolve_file_label(&self, _file_id: crate::FileId) -> Option<String> {
                None
            }
            fn resolve_package_dir(&self, _file_id: crate::FileId) -> Option<std::path::PathBuf> {
                Some(self.0.clone())
            }
        }

        let tmp = std::env::temp_dir().join(format!("pesto_pkg_file_comp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sub")).unwrap();
        std::fs::create_dir_all(tmp.join("subpkg")).unwrap();
        std::fs::write(tmp.join("BUILD.bazel"), "").unwrap();
        std::fs::write(tmp.join("foo.cc"), "").unwrap();
        std::fs::write(tmp.join("sub/bar.h"), "").unwrap();
        std::fs::write(tmp.join(".hidden"), "").unwrap();
        std::fs::write(tmp.join("subpkg/BUILD"), "").unwrap();
        std::fs::write(tmp.join("subpkg/ignored.cc"), "").unwrap();

        let mut analysis = Analysis::new(
            std::sync::Arc::new(PkgDirLoader(tmp.clone())),
            crate::InferenceOptions::default(),
        );
        let file_id = crate::FileId(0);
        let src = "cc_library(name = \"lib\", srcs = [\"$0\"], visibility = [\"$0\"])";
        let srcs_pos = pesto_syntax::TextSize::from(src.find("$0").unwrap() as u32);
        let vis_pos = pesto_syntax::TextSize::from((src.rfind("$0").unwrap() - 2) as u32);
        let clean = src.replace("$0", "");
        let mut change = crate::Change::default();
        change.create_file(
            file_id,
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Build,
                is_external: false,
            },
            clean,
        );
        analysis.apply_change(change);

        let items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id,
                    pos: srcs_pos,
                },
                None,
                false,
            )
            .unwrap()
            .expect("expected package file completions");
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"foo.cc"), "{labels:?}");
        assert!(labels.contains(&"sub/bar.h"), "{labels:?}");
        assert!(!labels.contains(&"BUILD.bazel"), "{labels:?}");
        assert!(!labels.contains(&".hidden"), "{labels:?}");
        assert!(!labels.contains(&"subpkg/ignored.cc"), "{labels:?}");

        let vis_items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id,
                    pos: vis_pos,
                },
                None,
                false,
            )
            .unwrap();
        assert!(
            vis_items.is_none(),
            "expected no file completions in visibility: {vis_items:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn auto_imports_do_not_load_transitive_repositories() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = crate::Fixture::new(&mut analysis.db);
        let info = pesto_common::FileInfo {
            api_context: pesto_bazel::APIContext::Bzl,
            is_external: false,
        };
        let file_id =
            fixture.add_file_with_options(&mut analysis.db, "//:main.bzl", "my_$0", info.clone());
        let (_, pos) = fixture.cursor_pos.unwrap();
        fixture.add_file_with_options(
            &mut analysis.db,
            "@npm//:defs.bzl",
            "load(\"@generated//:defs.bzl\", \"impl\")\nmy_alias = impl\n",
            pesto_common::FileInfo {
                is_external: true,
                ..info.clone()
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let transitive = pesto_common::FileId(999);
        loader.0.insert(
            "@generated//:defs.bzl".into(),
            crate::LoadFileResult {
                file_id: transitive,
                info,
                contents: Some("def impl(): pass\n".into()),
            },
        );
        let snapshot = analysis.snapshot();
        let items = snapshot
            .completions(FilePosition { file_id, pos }, None, false)
            .unwrap()
            .unwrap();
        assert!(
            items
                .iter()
                .any(|item| item.label == "my_alias" && !item.additional_text_edits.is_empty())
        );
        assert!(
            snapshot.file_contents(transitive).unwrap().is_none(),
            "eager inference read a transitive repository just to offer an import"
        );
    }

    #[test]
    fn test_auto_import_completions() {
        let (mut analysis, loader) = Analysis::new_for_test();
        let mut fixture = crate::Fixture::new(&mut analysis.db);
        let main_id = fixture.add_file_with_options(
            &mut analysis.db,
            "//:main.bzl",
            "my_$0",
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: false,
            },
        );
        let (_, pos) = fixture.cursor_pos.unwrap();
        fixture.add_file_with_options(
            &mut analysis.db,
            "//:defs.bzl",
            "def my_helper():\n    pass\n\ndef _private_helper():\n    pass\n",
            pesto_common::FileInfo {
                api_context: pesto_bazel::APIContext::Bzl,
                is_external: false,
            },
        );
        loader.add_files_from_fixture(&analysis.db, &fixture);
        let items = analysis
            .snapshot()
            .completions(
                FilePosition {
                    file_id: main_id,
                    pos,
                },
                None,
                false,
            )
            .unwrap()
            .expect("expected auto-import completions");
        let helper = items
            .iter()
            .find(|i| i.label == "my_helper")
            .expect("expected my_helper auto-import");
        assert!(!helper.additional_text_edits.is_empty());
        assert!(
            helper.additional_text_edits[0]
                .new_text
                .contains("load(\"//:defs.bzl\", \"my_helper\")")
        );
        assert!(!items.iter().any(|i| i.label == "_private_helper"));
    }
}
