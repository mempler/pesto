use std::fmt::Debug;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use salsa::ParallelDatabase;
use starpls_bazel::bzlmod::GeneratedRepoSpec;
use starpls_bazel::bzlmod::ModuleMetadata;
use starpls_bazel::bzlmod::ResolvedModuleVersion;
use starpls_bazel::APIContext;
use starpls_bazel::Builtins;
use starpls_common::Db;
use starpls_common::Diagnostic;
use starpls_common::Dialect;
use starpls_common::File;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_common::LoadItemCandidate;
use starpls_common::ResolvedPath;
use starpls_hir::BuiltinDefs;
pub use starpls_hir::Cancelled;
use starpls_hir::Db as _;
#[cfg(test)]
use starpls_hir::Fixture;
use starpls_hir::GlobalContext;
pub use starpls_hir::InferenceOptions;
use starpls_syntax::LineIndex;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

pub use crate::call_hierarchy::CallHierarchyIncomingCall;
pub use crate::call_hierarchy::CallHierarchyItem;
pub use crate::call_hierarchy::CallHierarchyOutgoingCall;
pub use crate::code_actions::CodeAction;
pub use crate::code_actions::CodeActionKind;
pub use crate::code_lens::CodeLens;
pub use crate::completions::CompletionItem;
pub use crate::completions::CompletionItemKind;
pub use crate::completions::CompletionMode;
pub use crate::completions::Edit;
pub use crate::completions::InsertReplaceEdit;
pub use crate::completions::TextEdit;
pub use crate::document_highlight::DocumentHighlight;
pub use crate::document_highlight::DocumentHighlightKind;
pub use crate::document_links::DocumentLink;
pub use crate::document_links::DocumentLinkTarget;
pub use crate::document_symbols::DocumentSymbol;
pub use crate::document_symbols::SymbolKind;
pub use crate::document_symbols::SymbolTag;
pub use crate::folding_range::FoldingRange;
pub use crate::folding_range::FoldingRangeKind;
pub use crate::hover::Hover;
pub use crate::hover::Markup;
pub use crate::inlay_hints::InlayHint;
pub use crate::inlay_hints::InlayHintKind;
pub use crate::selection_range::SelectionRange;
pub use crate::semantic_tokens::semantic_token_modifier;
pub use crate::semantic_tokens::SemanticToken;
pub use crate::semantic_tokens::SemanticTokenType;
pub use crate::signature_help::ParameterInfo;
pub use crate::signature_help::SignatureHelp;
pub use crate::signature_help::SignatureInfo;
pub use crate::workspace_symbols::WorkspaceSymbol;

mod build_diagnostics;
mod build_targets;
mod bzlmod;
mod call_hierarchy;
mod code_actions;
mod code_lens;
mod completions;
mod diagnostics;
mod document_highlight;
mod document_links;
mod document_symbols;
mod find_references;
mod folding_range;
mod goto_definition;
mod goto_type_definition;
mod hover;
mod inlay_hints;
mod line_index;
mod linked_editing;
mod module_diagnostics;
mod rename;
mod selection_range;
mod semantic_tokens;
mod show_hir;
mod show_syntax_tree;
mod signature_help;
mod util;
mod will_rename_files;
mod workspace_symbols;

pub type Cancellable<T> = Result<T, Cancelled>;
pub type FileEdits = Vec<(FileId, Vec<TextEdit>)>;

#[salsa::db(starpls_common::Jar, starpls_hir::Jar)]
pub(crate) struct Database {
    builtin_defs: Arc<DashMap<Dialect, BuiltinDefs>>,
    storage: salsa::Storage<Self>,
    files: Arc<DashMap<FileId, File>>,
    loader: Arc<dyn FileLoader>,
    gcx: Arc<GlobalContext>,
    prelude_file: Option<FileId>,
    all_workspace_targets: Arc<Vec<String>>,
    module_registry: Arc<dyn ModuleRegistry>,
}

impl Database {
    fn apply_file_changes(&mut self, changes: Vec<(FileId, FileChange)>) {
        let gcx = self.gcx.clone();
        let _guard = gcx.cancel();
        for (file_id, change) in changes {
            match change {
                FileChange::Create {
                    dialect,
                    info,
                    contents,
                } => {
                    self.create_file(file_id, dialect, info, contents);
                }
                FileChange::Update { contents } => {
                    self.update_file(file_id, contents);
                }
            }
        }
    }
}

impl salsa::Database for Database {}

impl salsa::ParallelDatabase for Database {
    fn snapshot(&self) -> salsa::Snapshot<Self> {
        salsa::Snapshot::new(Database {
            builtin_defs: self.builtin_defs.clone(),
            files: self.files.clone(),
            gcx: self.gcx.clone(),
            loader: self.loader.clone(),
            storage: self.storage.snapshot(),
            prelude_file: self.prelude_file,
            all_workspace_targets: self.all_workspace_targets.clone(),
            module_registry: Arc::clone(&self.module_registry),
        })
    }
}

impl starpls_common::Db for Database {
    fn create_file(
        &mut self,
        file_id: FileId,
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    ) -> File {
        let file = File::new(self, file_id, dialect, info, contents);
        self.files.insert(file_id, file);
        file
    }

    fn update_file(&mut self, file_id: FileId, contents: String) {
        if let Some(file) = self.files.get(&file_id).map(|file_id| *file_id) {
            file.set_contents(self).to(contents);
        }
    }

    fn load_file(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<File>> {
        let res = match self.loader.load_file(path, dialect, from)? {
            Some(res) => res,
            None => return Ok(None),
        };
        Ok(Some(match self.files.entry(res.file_id) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(File::new(
                self,
                res.file_id,
                dialect,
                res.info,
                res.contents.unwrap_or_default(),
            )),
        }))
    }

    fn get_file(&self, file_id: FileId) -> Option<File> {
        self.files.get(&file_id).map(|file| *file)
    }

    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        let dialect = match self.get_file(from) {
            Some(file) => file.dialect(self),
            None => return Ok(None),
        };
        self.loader.list_load_candidates(path, dialect, from)
    }

    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>> {
        let mut resolved_path = match self.loader.resolve_path(path, dialect, from)? {
            Some(resolved_path) => resolved_path,
            None => return Ok(None),
        };

        if let ResolvedPath::BuildTarget {
            build_file,
            ref mut contents,
            ..
        } = resolved_path
        {
            if let Entry::Vacant(entry) = self.files.entry(build_file) {
                entry.insert(File::new(
                    self,
                    build_file,
                    Dialect::Bazel,
                    Some(FileInfo::Bazel {
                        api_context: APIContext::Build,
                        is_external: false,
                    }),
                    contents.take().unwrap_or_default(),
                ));
            }
        }

        Ok(Some(resolved_path))
    }

    fn resolve_build_file(&self, file_id: FileId) -> Option<String> {
        self.loader.resolve_build_file(file_id)
    }

    fn resolve_file_label(&self, file_id: FileId) -> Option<String> {
        self.loader.resolve_file_label(file_id)
    }

    fn resolve_package_dir(&self, file_id: FileId) -> Option<PathBuf> {
        self.loader.resolve_package_dir(file_id)
    }
}

impl starpls_hir::Db for Database {
    fn set_builtin_defs(&mut self, dialect: Dialect, builtins: Builtins, rules: Builtins) {
        let defs = match self.builtin_defs.entry(dialect) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                entry.insert(BuiltinDefs::new(self, builtins, rules));
                return;
            }
        };
        defs.set_builtins(self).to(builtins);
    }

    fn get_builtin_defs(&self, dialect: &Dialect) -> BuiltinDefs {
        self.builtin_defs
            .get(dialect)
            .map(|defs| *defs)
            .unwrap_or(BuiltinDefs::new(
                self,
                Builtins::default(),
                Builtins::default(),
            ))
    }

    fn set_bazel_prelude_file(&mut self, file_id: FileId) {
        self.prelude_file = Some(file_id)
    }

    fn get_bazel_prelude_file(&self) -> Option<FileId> {
        self.prelude_file
    }

    fn set_all_workspace_targets(&mut self, targets: Vec<String>) {
        self.all_workspace_targets = Arc::new(targets)
    }

    fn get_all_workspace_targets(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.all_workspace_targets)
    }

    fn gcx(&self) -> &GlobalContext {
        &self.gcx
    }
}

#[derive(Debug)]
enum FileChange {
    Create {
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    },
    Update {
        contents: String,
    },
}

/// A batch of changes to be applied to the database. For now, this consists simply of a map of changed file IDs to
/// their updated contents.
#[derive(Debug, Default)]
pub struct Change {
    changed_files: Vec<(FileId, FileChange)>,
}

impl Change {
    pub fn create_file(
        &mut self,
        file_id: FileId,
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    ) {
        self.changed_files.push((
            file_id,
            FileChange::Create {
                dialect,
                info,
                contents,
            },
        ))
    }

    pub fn update_file(&mut self, file_id: FileId, contents: String) {
        self.changed_files
            .push((file_id, FileChange::Update { contents }))
    }
}

/// Provides the main API for querying facts about the source code. This wraps the main `Database` struct.
pub struct Analysis {
    db: Database,
}

impl Analysis {
    pub fn new(loader: Arc<dyn FileLoader>, options: InferenceOptions) -> Self {
        Self {
            db: Database {
                builtin_defs: Default::default(),
                files: Default::default(),
                gcx: Arc::new(GlobalContext::new(options)),
                storage: Default::default(),
                loader,
                prelude_file: None,
                all_workspace_targets: Arc::default(),
                module_registry: Arc::new(NoopModuleRegistry),
            },
        }
    }

    pub fn apply_change(&mut self, change: Change) {
        self.db.apply_file_changes(change.changed_files);
    }

    pub fn snapshot(&self) -> AnalysisSnapshot {
        AnalysisSnapshot {
            db: self.db.snapshot(),
        }
    }

    pub fn set_builtin_defs(&mut self, builtins: Builtins, rules: Builtins) {
        self.db.set_builtin_defs(Dialect::Bazel, builtins, rules);
    }

    pub fn set_bazel_prelude_file(&mut self, file_id: FileId) {
        self.db.set_bazel_prelude_file(file_id);
    }

    pub fn set_all_workspace_targets(&mut self, targets: Vec<String>) {
        self.db.set_all_workspace_targets(targets);
    }

    pub fn set_module_registry(&mut self, registry: Arc<dyn ModuleRegistry>) {
        self.db.module_registry = registry;
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> (Analysis, Arc<SimpleFileLoader>) {
        Self::new_for_test_with_options(Default::default())
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_with_options(
        options: InferenceOptions,
    ) -> (Analysis, Arc<SimpleFileLoader>) {
        let loader = Arc::new(SimpleFileLoader::default());
        let analysis = Analysis::new(loader.clone(), options);
        (analysis, loader)
    }

    #[cfg(test)]
    pub(crate) fn from_single_file_fixture(fixture: &str) -> (Analysis, Fixture) {
        let (mut analysis, loader) = Self::new_for_test();
        let (fixture, _) = Fixture::from_single_file(&mut analysis.db, fixture);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        (analysis, fixture)
    }
}

pub struct AnalysisSnapshot {
    db: salsa::Snapshot<Database>,
}

impl AnalysisSnapshot {
    pub fn code_actions(
        &self,
        file_id: FileId,
        range: TextRange,
    ) -> Cancellable<Option<Vec<CodeAction>>> {
        self.query(|db| code_actions::code_actions(db, file_id, range))
    }

    pub fn code_lens(&self, file_id: FileId) -> Cancellable<Option<Vec<CodeLens>>> {
        self.query(|db| code_lens::code_lens(db, file_id))
    }

    pub fn prepare_call_hierarchy(
        &self,
        pos: FilePosition,
    ) -> Cancellable<Option<Vec<CallHierarchyItem>>> {
        self.query(|db| call_hierarchy::prepare_call_hierarchy(db, pos))
    }

    pub fn incoming_calls(
        &self,
        pos: FilePosition,
    ) -> Cancellable<Option<Vec<CallHierarchyIncomingCall>>> {
        self.query(|db| call_hierarchy::incoming_calls(db, pos))
    }

    pub fn outgoing_calls(
        &self,
        pos: FilePosition,
    ) -> Cancellable<Option<Vec<CallHierarchyOutgoingCall>>> {
        self.query(|db| call_hierarchy::outgoing_calls(db, pos))
    }

    pub fn completions(
        &self,
        pos: FilePosition,
        trigger_character: Option<String>,
        allow_snippets: bool,
    ) -> Cancellable<Option<Vec<CompletionItem>>> {
        self.query(|db| completions::completions(db, pos, trigger_character, allow_snippets))
    }

    pub fn diagnostics(&self, file_id: FileId) -> Cancellable<Vec<Diagnostic>> {
        self.query(|db| diagnostics::diagnostics(db, file_id))
    }

    pub fn document_highlight(
        &self,
        pos: FilePosition,
    ) -> Cancellable<Option<Vec<DocumentHighlight>>> {
        self.query(|db| document_highlight::document_highlight(db, pos))
    }

    pub fn document_links(&self, file_id: FileId) -> Cancellable<Option<Vec<DocumentLink>>> {
        self.query(|db| document_links::document_links(db, file_id))
    }

    pub fn document_symbols(&self, file_id: FileId) -> Cancellable<Option<Vec<DocumentSymbol>>> {
        self.query(|db| document_symbols::document_symbols(db, file_id))
    }

    pub fn find_references(
        &self,
        pos: FilePosition,
        include_declaration: bool,
    ) -> Cancellable<Option<Vec<Location>>> {
        self.query(|db| find_references::find_references(db, pos, include_declaration))
    }

    pub fn folding_ranges(&self, file_id: FileId) -> Cancellable<Option<Vec<FoldingRange>>> {
        self.query(|db| folding_range::folding_ranges(db, file_id))
    }

    pub fn goto_definition(
        &self,
        pos: FilePosition,
        skip_re_exports: bool,
    ) -> Cancellable<Option<Vec<LocationLink>>> {
        self.query(|db| goto_definition::goto_definition(db, pos, skip_re_exports))
    }

    pub fn goto_type_definition(&self, pos: FilePosition) -> Cancellable<Option<Vec<Location>>> {
        self.query(|db| goto_type_definition::goto_type_definition(db, pos))
    }

    pub fn hover(&self, pos: FilePosition) -> Cancellable<Option<Hover>> {
        self.query(|db| hover::hover(db, pos))
    }

    pub fn inlay_hints(
        &self,
        file_id: FileId,
        range: TextRange,
    ) -> Cancellable<Option<Vec<InlayHint>>> {
        self.query(|db| inlay_hints::inlay_hints(db, file_id, range))
    }

    pub fn line_index(&self, file_id: FileId) -> Cancellable<Option<&LineIndex>> {
        self.query(move |db| line_index::line_index(db, file_id))
    }

    pub fn linked_editing_ranges(&self, pos: FilePosition) -> Cancellable<Option<Vec<TextRange>>> {
        self.query(|db| linked_editing::linked_editing_ranges(db, pos))
    }

    pub fn will_rename_files(&self, renames: Vec<(String, String)>) -> Cancellable<FileEdits> {
        self.query(|db| will_rename_files::will_rename_files(db, &renames))
    }

    pub fn prepare_rename(&self, pos: FilePosition) -> Cancellable<Option<(TextRange, String)>> {
        self.query(|db| rename::prepare_rename(db, pos))
    }

    pub fn rename(
        &self,
        pos: FilePosition,
        new_name: &str,
    ) -> Cancellable<Result<Option<FileEdits>, String>> {
        self.query(|db| rename::rename(db, pos, new_name))
    }

    pub fn selection_ranges(
        &self,
        file_id: FileId,
        positions: Vec<TextSize>,
    ) -> Cancellable<Option<Vec<SelectionRange>>> {
        self.query(|db| selection_range::selection_ranges(db, file_id, positions))
    }

    pub fn semantic_tokens(
        &self,
        file_id: FileId,
        range: Option<TextRange>,
    ) -> Cancellable<Option<Vec<SemanticToken>>> {
        self.query(|db| semantic_tokens::semantic_tokens(db, file_id, range))
    }

    pub fn show_hir(&self, file_id: FileId) -> Cancellable<Option<String>> {
        self.query(|db| show_hir::show_hir(db, file_id))
    }

    pub fn show_syntax_tree(&self, file_id: FileId) -> Cancellable<Option<String>> {
        self.query(|db| show_syntax_tree::show_syntax_tree(db, file_id))
    }

    pub fn signature_help(&self, pos: FilePosition) -> Cancellable<Option<SignatureHelp>> {
        self.query(|db| signature_help::signature_help(db, pos))
    }

    pub fn workspace_symbols(&self, query: String) -> Cancellable<Vec<WorkspaceSymbol>> {
        self.query(|db| workspace_symbols::workspace_symbols(db, &query))
    }

    /// Helper method to handle Salsa cancellations.
    fn query<'a, F, T>(&'a self, f: F) -> Cancellable<T>
    where
        F: FnOnce(&'a Database) -> T + panic::UnwindSafe,
    {
        starpls_hir::Cancelled::catch(|| f(&self.db))
    }
}

impl panic::RefUnwindSafe for AnalysisSnapshot {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub file_id: FileId,
    pub range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationLink {
    Local {
        origin_selection_range: Option<TextRange>,
        target_range: TextRange,
        target_selection_range: TextRange,
        target_file_id: FileId,
    },
    External {
        origin_selection_range: Option<TextRange>,
        target_path: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilePosition {
    pub file_id: FileId,
    pub pos: TextSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadFileResult {
    pub file_id: FileId,
    pub dialect: Dialect,
    pub info: Option<FileInfo>,
    pub contents: Option<String>,
}

/// A trait for loading a path and listing its exported symbols.
pub trait FileLoader: Send + Sync + 'static {
    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>>;

    /// Open the Starlark file corresponding to the given `path` and of the given `Dialect`.
    fn load_file(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<LoadFileResult>>;

    /// Returns a list of Starlark modules that can be loaded from the given `path`.
    fn list_load_candidates(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>>;

    /// If the specified file is a BUILD file, returns its package.
    fn resolve_build_file(&self, file_id: FileId) -> Option<String>;

    /// Returns the workspace-relative Bazel label for the given file, or `None` if external.
    fn resolve_file_label(&self, file_id: FileId) -> Option<String>;

    /// Returns the filesystem directory containing the given file, if known.
    fn resolve_package_dir(&self, file_id: FileId) -> Option<PathBuf>;
}

/// Provides Bazel Central Registry metadata and resolved Bzlmod state for `MODULE.bazel`.
pub trait ModuleRegistry: Send + Sync + 'static {
    fn list_modules(&self) -> Vec<String>;
    fn module_metadata(&self, name: &str, allow_network: bool) -> Option<ModuleMetadata>;
    fn resolved_version(&self, name: &str) -> Option<ResolvedModuleVersion>;
    fn extension_generated_repos(&self, bzl_file: &str, ext_name: &str) -> Vec<String>;
    fn extension_generated_repo_specs(
        &self,
        bzl_file: &str,
        ext_name: &str,
    ) -> Vec<GeneratedRepoSpec> {
        self.extension_generated_repos(bzl_file, ext_name)
            .into_iter()
            .map(|name| GeneratedRepoSpec {
                name,
                repo_rule_id: None,
            })
            .collect()
    }
}

struct NoopModuleRegistry;

impl ModuleRegistry for NoopModuleRegistry {
    fn list_modules(&self) -> Vec<String> {
        Vec::new()
    }

    fn module_metadata(&self, _name: &str, _allow_network: bool) -> Option<ModuleMetadata> {
        None
    }

    fn resolved_version(&self, _name: &str) -> Option<ResolvedModuleVersion> {
        None
    }

    fn extension_generated_repos(&self, _bzl_file: &str, _ext_name: &str) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakeModuleRegistry {
    pub(crate) modules: Vec<String>,
    pub(crate) metadata: std::collections::HashMap<String, ModuleMetadata>,
    pub(crate) resolved: std::collections::HashMap<String, ResolvedModuleVersion>,
    pub(crate) ext_repos: std::collections::HashMap<(String, String), Vec<String>>,
}

#[cfg(test)]
impl ModuleRegistry for FakeModuleRegistry {
    fn list_modules(&self) -> Vec<String> {
        self.modules.clone()
    }

    fn module_metadata(&self, name: &str, _allow_network: bool) -> Option<ModuleMetadata> {
        self.metadata.get(name).cloned()
    }

    fn resolved_version(&self, name: &str) -> Option<ResolvedModuleVersion> {
        self.resolved.get(name).cloned()
    }

    fn extension_generated_repos(&self, bzl_file: &str, ext_name: &str) -> Vec<String> {
        self.ext_repos
            .get(&(bzl_file.to_string(), ext_name.to_string()))
            .cloned()
            .unwrap_or_default()
    }
}

/// Simple implementation of [`FileLoader`] backed by a HashMap.
/// Mainly used for tests.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct SimpleFileLoader(DashMap<String, LoadFileResult>);

#[cfg(test)]
impl SimpleFileLoader {
    pub(crate) fn add_files_from_fixture(&self, db: &dyn Db, fixture: &Fixture) {
        for (path, file_id) in &fixture.path_to_file_id {
            let file = db.get_file(*file_id).unwrap();
            self.0.insert(
                path.to_string_lossy().to_string(),
                LoadFileResult {
                    file_id: *file_id,
                    dialect: file.dialect(db),
                    info: file.info(db),
                    contents: Some(file.contents(db).clone()),
                },
            );
        }
    }
}

#[cfg(test)]
impl FileLoader for SimpleFileLoader {
    fn resolve_path(
        &self,
        path: &str,
        _dialect: Dialect,
        _from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>> {
        Ok(self.0.get(path).map(|_| ResolvedPath::Source {
            path: PathBuf::from(path),
        }))
    }

    fn load_file(
        &self,
        path: &str,
        _dialect: Dialect,
        _from: FileId,
    ) -> anyhow::Result<Option<LoadFileResult>> {
        Ok(self.0.get(path).map(|res| res.clone()))
    }

    fn list_load_candidates(
        &self,
        _path: &str,
        _dialect: Dialect,
        _from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        Ok(None)
    }

    fn resolve_build_file(&self, file_id: FileId) -> Option<String> {
        self.0.iter().find_map(|entry| {
            if entry.value().file_id != file_id {
                return None;
            }
            let key = entry.key();
            if key.ends_with(":BUILD") || key.ends_with(":BUILD.bazel") {
                let pkg = key.strip_prefix("//")?.split(':').next()?;
                Some(pkg.to_string())
            } else {
                None
            }
        })
    }

    fn resolve_file_label(&self, file_id: FileId) -> Option<String> {
        self.0.iter().find_map(|entry| {
            if entry.value().file_id == file_id {
                Some(entry.key().clone())
            } else {
                None
            }
        })
    }

    fn resolve_package_dir(&self, _file_id: FileId) -> Option<PathBuf> {
        None
    }
}
