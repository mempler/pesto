//! Starlark and Bazel completions. Syntax chooses the provider before any
//! provider-specific type inference, registry lookup or directory listing.

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_hir::DisplayWithDb;
use pesto_hir::Name;
use pesto_hir::ScopeDef;
use pesto_hir::Semantics;
use pesto_hir::Type;
use pesto_syntax::TextRange;

use self::context::Context;
use crate::Database;
use crate::FilePosition;
use crate::util::unindent_doc;

mod context;
mod labels;
mod loads;
mod modules;
mod names;
#[cfg(test)]
mod tests;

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
    fn new(label: impl Into<String>, kind: CompletionItemKind) -> Self {
        Self {
            label: label.into(),
            kind,
            mode: None,
            filter_text: None,
            detail: None,
            documentation: None,
            is_snippet: false,
            additional_text_edits: Vec::new(),
            relevance: CompletionRelevance::VariableOrKeyword,
        }
    }

    fn replace_at(mut self, range: Option<TextRange>) -> Self {
        self.mode = range.map(|range| {
            CompletionMode::TextEdit(Edit::TextEdit(TextEdit {
                range,
                new_text: self.label.clone(),
            }))
        });
        self
    }

    fn symbol(db: &Database, name: &Name, def: &ScopeDef, ty: &Type) -> Self {
        let kind = match def {
            ScopeDef::Callable(_) => CompletionItemKind::Function,
            _ if ty.is_callable() => CompletionItemKind::Function,
            ScopeDef::Variable(v) if !v.is_user_defined() => CompletionItemKind::Module,
            _ => CompletionItemKind::Variable,
        };
        let doc = match def {
            ScopeDef::Callable(c) => c.doc(db),
            _ => ty.doc(db),
        };
        Self {
            detail: Some(ty.display(db).to_string()),
            documentation: format_doc(doc),
            ..Self::new(name.to_string(), kind)
        }
    }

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

pub(crate) fn completions(
    db: &Database,
    pos: FilePosition,
    trigger_character: Option<String>,
    allow_snippets: bool,
) -> Option<Vec<CompletionItem>> {
    let file = db.get_file(pos.file_id)?;
    let api = file.api_context(db);
    match api {
        APIContext::Bazelrc => {
            return crate::bazelrc::completions(db, pos, trigger_character, allow_snippets);
        }
        APIContext::Bazeliskrc => {
            return crate::bazeliskrc::completions(db, pos, trigger_character, allow_snippets);
        }
        _ => {}
    }
    let sema = Semantics::new(db);
    let root = sema.parse(file).syntax(db);
    let mut items = Vec::new();
    match context::analyze(&api, &root, pos.pos, trigger_character.as_deref())? {
        Context::NameRef(name) => {
            names::references(db, pos, &root, &name, allow_snippets, &mut items);
        }
        Context::Definition => {}
        Context::Dot(expr) => names::fields(db, sema.type_of_expr(file, &expr)?, &mut items),
        Context::Type => names::types(db, file, pos.pos, &mut items),
        Context::DictKey(expr) => {
            names::dict_keys(db, sema.type_of_expr(file, &expr)?, &mut items)?;
        }
        Context::LoadModule(text) => loads::paths(db, pos.file_id, &text, &mut items)?,
        Context::LoadItem(stmt, text) => loads::symbols(db, pos, &stmt, &text, &mut items)?,
        Context::Module(kind) => modules::complete(db, pos, &root, kind, &mut items)?,
        Context::Label(text) => labels::complete(db, pos, &text, &mut items),
        Context::PackageFile(text) => labels::files(db, pos.file_id, &text, &mut items),
    }
    Some(items)
}
