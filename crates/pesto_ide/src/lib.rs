use std::fmt::Debug;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use pesto_bazel::APIContext;
use pesto_bazel::Builtins;
use pesto_bazel::bazel_flags::FlagCatalog;
use pesto_bazel::bzlmod::GeneratedRepoSpec;
use pesto_bazel::bzlmod::ModuleMetadata;
use pesto_bazel::bzlmod::ResolvedModuleVersion;
use pesto_common::Db;
use pesto_common::Diagnostic;
use pesto_common::File;
use pesto_common::FileId;
use pesto_common::FileInfo;
use pesto_common::LoadItemCandidate;
use pesto_common::ResolvedPath;
use pesto_hir::BuiltinDefs;
pub use pesto_hir::Cancelled;
use pesto_hir::Db as _;
#[cfg(test)]
use pesto_hir::Fixture;
use pesto_hir::GlobalContext;
pub use pesto_hir::InferenceOptions;
use pesto_syntax::LineIndex;
use pesto_syntax::TextRange;
use pesto_syntax::TextSize;
use salsa::ParallelDatabase;

pub use crate::build_targets::index::TargetPage;
pub use crate::build_targets::index::WorkspaceTarget;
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
pub use crate::semantic_tokens::SemanticToken;
pub use crate::semantic_tokens::SemanticTokenType;
pub use crate::semantic_tokens::semantic_token_modifier;
pub use crate::signature_help::ParameterInfo;
pub use crate::signature_help::SignatureHelp;
pub use crate::signature_help::SignatureInfo;
pub use crate::type_explanation::TypeExplanation;
pub use crate::workspace_symbols::WorkspaceSymbol;

mod bazeliskrc;
mod bazelrc;
mod build_diagnostics;
mod build_targets;
mod builtin_stubs;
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
mod type_explanation;
mod util;
mod will_rename_files;
mod workspace_symbols;

pub type Cancellable<T> = Result<T, Cancelled>;
pub type FileEdits = Vec<(FileId, Vec<TextEdit>)>;

#[salsa::db(pesto_common::Jar, pesto_hir::Jar)]
pub(crate) struct Database {
    builtin_defs: Arc<OnceLock<BuiltinDefs>>,
    storage: salsa::Storage<Self>,
    files: Arc<DashMap<FileId, File>>,
    workspace_index: Arc<build_targets::index::WorkspaceIndex>,
    loader: Arc<dyn FileLoader>,
    gcx: GlobalContext,
    prelude_file: Option<FileId>,
    all_workspace_targets: Arc<build_targets::index::QueryTargets>,
    module_registry: Arc<dyn ModuleRegistry>,
    flag_catalog: Arc<FlagCatalog>,
}

impl Database {
    /// Path interning precedes publication. A second worker may receive an ID
    /// without text before the first worker has inserted its Salsa input.
    fn publish_loaded_file(
        &self,
        id: FileId,
        contents: &mut Option<String>,
        info: impl FnOnce() -> FileInfo,
    ) -> anyhow::Result<File> {
        if let Some(file) = self.get_file(id) {
            return Ok(file);
        }

        // Keep disk access and loader callbacks outside the shard lock.
        // A concurrent publication wins even when the fallback read failed.
        let contents = match contents.take() {
            Some(text) => Ok(text),
            None => self
                .loader
                .file_path(id)
                .ok_or_else(|| anyhow::anyhow!("No contents or path for {id:?}"))
                .and_then(|path| std::fs::read_to_string(path).map_err(Into::into)),
        };
        let info = info();
        match self.files.entry(id) {
            Entry::Occupied(entry) => Ok(*entry.get()),
            Entry::Vacant(entry) => {
                let file = File::new(self, id, info, contents?);
                entry.insert(file);
                self.workspace_index.mark_dirty(id);
                Ok(file)
            }
        }
    }

    fn advance_inference_revision(&mut self) -> GlobalContext {
        let next = self.gcx.next_revision();
        std::mem::replace(&mut self.gcx, next)
    }

    // Stub and Bazel refreshes finish independently. Each updates only the
    // input it owns, preserving the newest version of the other input.
    fn replace_builtin_inputs(&mut self, builtins: Option<Builtins>, rules: Option<Builtins>) {
        let previous = self.advance_inference_revision();
        let _guard = previous.cancel();
        self.workspace_index.invalidate_proofs();
        let defs = self.get_builtin_defs();
        if let Some(builtins) = builtins {
            defs.set_builtins(self).to(builtins);
        }
        if let Some(rules) = rules {
            defs.set_rules(self).to(rules);
        }
    }

    fn apply_file_changes(&mut self, changes: Vec<(FileId, FileChange)>) {
        if changes.is_empty() {
            return;
        }
        // Creating even a previously loaded overlay can replace a Salsa
        // input or change how a symlink resolves. Reuse only on updates.
        let mut edits = Some(Vec::new());
        let gcx = self.gcx.clone();
        let guard = gcx.cancel();
        let mut stale_packages = std::collections::BTreeSet::new();
        for (file_id, change) in changes {
            if !self.all_workspace_targets.labels.is_empty()
                && let Some(file) = self.get_file(file_id)
                && file.api_context(self) == APIContext::Build
                && !file.is_external(self)
                && self.loader.repository_id(file_id).is_empty()
                && let Some(package) = self.resolve_build_file(file_id)
            {
                stale_packages.insert(package);
            }
            match change {
                FileChange::Create { info, contents } => {
                    edits = None;
                    self.create_file(file_id, info, contents);
                }
                FileChange::Update { contents } => {
                    if let Some(file) = self.get_file(file_id) {
                        if file.contents(self) == &contents {
                            continue;
                        }
                        if let Some(edited) = &mut edits {
                            edited.push(file);
                        }
                        self.update_file(file_id, contents);
                    } else {
                        edits = None;
                    }
                }
                FileChange::Remove => {
                    edits = None;
                    // Invalidate readers of the old Salsa input before forgetting its identity.
                    self.update_file(file_id, String::new());
                    self.files.remove(&file_id);
                    if self.prelude_file == Some(file_id) {
                        self.prelude_file = None;
                    }
                }
            }
        }
        if !stale_packages.is_empty() {
            Arc::make_mut(&mut self.all_workspace_targets).invalidate(&stale_packages);
        }
        self.gcx = match edits {
            Some(edited) => guard.next_revision_after_edits(
                &edited,
                self.prelude_file.and_then(|id| self.get_file(id)),
            ),
            None => gcx.next_revision(),
        };
    }
}

impl salsa::Database for Database {}

impl ParallelDatabase for Database {
    fn snapshot(&self) -> salsa::Snapshot<Self> {
        self.snapshot_with_context(self.gcx.clone())
    }
}

impl Database {
    fn snapshot_with_context(&self, gcx: GlobalContext) -> salsa::Snapshot<Self> {
        salsa::Snapshot::new(Self {
            builtin_defs: Arc::clone(&self.builtin_defs),
            files: Arc::clone(&self.files),
            workspace_index: Arc::clone(&self.workspace_index),
            gcx,
            loader: Arc::clone(&self.loader),
            storage: self.storage.snapshot(),
            prelude_file: self.prelude_file,
            all_workspace_targets: Arc::clone(&self.all_workspace_targets),
            module_registry: Arc::clone(&self.module_registry),
            flag_catalog: Arc::clone(&self.flag_catalog),
        })
    }
}

impl Db for Database {
    fn create_file(&mut self, file_id: FileId, info: FileInfo, contents: String) -> File {
        let file = File::new(self, file_id, info, contents);
        self.files.insert(file_id, file);
        self.workspace_index.mark_dirty(file_id);
        file
    }

    fn update_file(&mut self, file_id: FileId, contents: String) {
        if let Some(file) = self.files.get(&file_id).map(|file_id| *file_id) {
            file.set_contents(self).to(contents);
            self.workspace_index.mark_dirty(file_id);
        }
    }

    fn load_file(&self, path: &str, from: FileId) -> anyhow::Result<Option<File>> {
        let Some(mut res) = self.loader.load_file(path, from)? else {
            return Ok(None);
        };
        self.publish_loaded_file(res.file_id, &mut res.contents, || res.info)
            .map(Some)
    }

    fn get_file(&self, file_id: FileId) -> Option<File> {
        self.files.get(&file_id).map(|file| *file)
    }

    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        self.loader.list_load_candidates(path, from)
    }

    fn resolve_path(&self, path: &str, from: FileId) -> anyhow::Result<Option<ResolvedPath>> {
        let Some(mut resolved_path) = self.loader.resolve_path(path, from)? else {
            return Ok(None);
        };

        if let ResolvedPath::BuildTarget {
            build_file,
            contents,
            ..
        } = &mut resolved_path
        {
            self.publish_loaded_file(*build_file, contents, || FileInfo {
                api_context: APIContext::Build,
                is_external: self
                    .loader
                    .workspace_root()
                    .zip(self.loader.file_path(*build_file))
                    .is_some_and(|(workspace, path)| !path.starts_with(workspace)),
            })?;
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

impl pesto_hir::Db for Database {
    fn set_builtin_defs(&mut self, builtins: Builtins, rules: Builtins) {
        self.replace_builtin_inputs(Some(builtins), Some(rules));
    }

    fn get_builtin_defs(&self) -> BuiltinDefs {
        // Retained types must refer to the same Salsa input even before
        // the first Bazel metadata or stub refresh.
        *self
            .builtin_defs
            .get_or_init(|| BuiltinDefs::new(self, Builtins::default(), Builtins::default()))
    }

    fn set_bazel_prelude_file(&mut self, file_id: FileId) {
        let previous = self.advance_inference_revision();
        let _guard = previous.cancel();
        self.workspace_index.invalidate_proofs();
        self.prelude_file = Some(file_id);
    }

    fn get_bazel_prelude_file(&self) -> Option<FileId> {
        self.prelude_file
    }

    fn set_all_workspace_targets(&mut self, targets: Vec<String>) {
        self.all_workspace_targets = Arc::new(targets.into());
    }

    fn get_all_workspace_targets(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.all_workspace_targets.labels)
    }

    fn gcx(&self) -> &GlobalContext {
        &self.gcx
    }
}

#[derive(Debug)]
enum FileChange {
    Create { info: FileInfo, contents: String },
    Update { contents: String },
    Remove,
}

/// A batch of changes to be applied to the database. For now, this consists simply of a map of changed file IDs to
/// their updated contents.
#[derive(Debug, Default)]
pub struct Change {
    changed_files: Vec<(FileId, FileChange)>,
}

impl Change {
    pub fn remove_file(&mut self, file_id: FileId) {
        self.changed_files.push((file_id, FileChange::Remove));
    }

    pub fn create_file(&mut self, file_id: FileId, info: FileInfo, contents: String) {
        self.changed_files
            .push((file_id, FileChange::Create { info, contents }));
    }

    pub fn update_file(&mut self, file_id: FileId, contents: String) {
        self.changed_files
            .push((file_id, FileChange::Update { contents }));
    }
}

/// Provides the main API for querying facts about the source code. This wraps the main `Database` struct.
pub struct Analysis {
    db: Database,
}

/// Match the type inference writer to the server's admission decision.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RequestClass {
    Interactive,
    Scan,
}

impl Analysis {
    pub fn new(loader: Arc<dyn FileLoader>, options: InferenceOptions) -> Self {
        Self {
            db: Database {
                builtin_defs: Default::default(),
                files: Default::default(),
                gcx: GlobalContext::new(options),
                storage: Default::default(),
                loader,
                prelude_file: None,
                workspace_index: Arc::default(),
                all_workspace_targets: Arc::default(),
                module_registry: Arc::new(NoopModuleRegistry),
                flag_catalog: Arc::new(FlagCatalog::empty()),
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

    /// Preserve request cancellation and the selected writer across all IDE
    /// queries, including type lookups in dependencies.
    pub fn request_snapshot(
        &self,
        class: RequestClass,
        cancelled: Arc<AtomicBool>,
    ) -> AnalysisSnapshot {
        let gcx = match class {
            RequestClass::Interactive => self.db.gcx.interactive(),
            RequestClass::Scan => self.db.gcx.clone(),
        };
        AnalysisSnapshot {
            db: self
                .db
                .snapshot_with_context(gcx.with_cancellation(cancelled)),
        }
    }

    /// Latency-sensitive reads share inputs and cancellation with file checks,
    /// but do not queue behind their type inference.
    pub fn interactive_snapshot(&self) -> AnalysisSnapshot {
        AnalysisSnapshot {
            db: self.db.snapshot_with_context(self.db.gcx.interactive()),
        }
    }

    pub fn set_builtin_defs(&mut self, builtins: Builtins, rules: Builtins) {
        self.db.set_builtin_defs(builtins, rules);
    }

    pub fn set_builtin_globals(&mut self, globals: Builtins) {
        self.db.replace_builtin_inputs(Some(globals), None);
    }

    pub fn set_rule_defs(&mut self, rules: Builtins) {
        self.db.replace_builtin_inputs(None, Some(rules));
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

    pub fn set_flag_catalog(&mut self, catalog: FlagCatalog) {
        self.db.flag_catalog = Arc::new(catalog);
    }

    pub fn inference_stats(&self) -> String {
        self.db.gcx.inference_stats()
    }

    pub fn invalidate_type_inference(&mut self) {
        let previous = self.db.advance_inference_revision();
        let _guard = previous.cancel();
        self.db.workspace_index.invalidate_proofs();
    }

    pub fn audit_builtin_type_refs(&self) -> Vec<String> {
        pesto_hir::audit_builtin_type_refs(&self.db)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> (Self, Arc<SimpleFileLoader>) {
        Self::new_for_test_with_options(Default::default())
    }

    #[cfg(test)]
    pub(crate) fn new_for_test_with_options(
        options: InferenceOptions,
    ) -> (Self, Arc<SimpleFileLoader>) {
        let loader = Arc::new(SimpleFileLoader::default());
        let loader_copy = Arc::clone(&loader);
        let analysis = Self::new(loader_copy, options);
        (analysis, loader)
    }

    #[cfg(test)]
    pub(crate) fn from_single_file_fixture(fixture: &str) -> (Self, Fixture) {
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

    /// Query the primary writer after revision validation. Files that never
    /// receive a type check (such as rc files) take the conservative path.
    pub fn reusable_diagnostics(
        &self,
        mut candidates: Vec<FileId>,
    ) -> Cancellable<rustc_hash::FxHashSet<FileId>> {
        self.query(move |db| {
            db.workspace_index.filter_visibility(&mut candidates);
            let files: Vec<_> = candidates
                .iter()
                .filter_map(|&id| Some((id, db.get_file(id)?)))
                .collect();
            db.gcx.with_tcx(db, |tcx| {
                files
                    .iter()
                    .filter_map(|&(id, file)| tcx.has_checked_file(file).then_some(id))
                    .collect()
            })
        })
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

    pub fn goto_type_definition(
        &self,
        pos: FilePosition,
    ) -> Cancellable<Option<Vec<LocationLink>>> {
        self.query(|db| goto_type_definition::goto_type_definition(db, pos))
    }

    pub fn virtual_document(&self, virtual_path: &str) -> Cancellable<Option<String>> {
        self.query(|db| builtin_stubs::render_virtual_document(db, virtual_path))
    }

    pub fn virtual_goto_definition(
        &self,
        virtual_path: &str,
        pos: TextSize,
    ) -> Cancellable<Option<Vec<LocationLink>>> {
        self.query(|db| builtin_stubs::virtual_goto_definition(db, virtual_path, pos))
    }

    pub fn virtual_hover(&self, virtual_path: &str, pos: TextSize) -> Cancellable<Option<Hover>> {
        self.query(|db| builtin_stubs::virtual_hover(db, virtual_path, pos))
    }

    pub fn virtual_document_symbols(
        &self,
        virtual_path: &str,
    ) -> Cancellable<Option<Vec<DocumentSymbol>>> {
        self.query(|db| builtin_stubs::virtual_document_symbols(db, virtual_path))
    }

    pub fn inferred_type(&self, pos: FilePosition) -> Cancellable<Option<String>> {
        self.query(|db| type_explanation::inferred_type(db, pos))
    }

    pub fn explain_type(&self, pos: FilePosition) -> Cancellable<Option<TypeExplanation>> {
        self.query(|db| type_explanation::explain_type(db, pos))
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

    pub fn is_target_rename(&self, pos: FilePosition) -> Cancellable<bool> {
        self.query(|db| build_targets::target_at_position(db, pos).is_some())
    }

    pub fn file_contents(&self, id: FileId) -> Cancellable<Option<&str>> {
        self.query(|db| db.get_file(id).map(|file| file.contents(db).as_str()))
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
        Cancelled::catch(|| f(&self.db))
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
    Virtual {
        origin_selection_range: Option<TextRange>,
        target_range: TextRange,
        target_selection_range: TextRange,
        virtual_path: String,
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
    pub info: FileInfo,
    pub contents: Option<String>,
}

/// A trait for loading a path and listing its exported symbols.
pub trait FileLoader: Send + Sync + 'static {
    /// Canonical repository identity. The empty string denotes the main repository.
    fn repository_id(&self, _file_id: FileId) -> String {
        String::new()
    }

    /// Return a cached mapping for an apparent repository name without the @ sign.
    fn canonical_repository_id(&self, _from_repository: &str, _apparent: &str) -> Option<String> {
        None
    }

    fn resolve_path(&self, path: &str, from: FileId) -> anyhow::Result<Option<ResolvedPath>>;

    /// Open the Bazel Starlark file corresponding to the given `path`.
    fn load_file(&self, path: &str, from: FileId) -> anyhow::Result<Option<LoadFileResult>>;

    /// Returns a list of Bazel Starlark modules that can be loaded from the given `path`.
    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>>;

    /// If the specified file is a BUILD file, returns its package.
    fn resolve_build_file(&self, file_id: FileId) -> Option<String>;

    /// Returns the workspace-relative Bazel label for the given file, or `None` if external.
    fn resolve_file_label(&self, file_id: FileId) -> Option<String>;

    /// Returns the filesystem directory containing the given file, if known.
    fn resolve_package_dir(&self, file_id: FileId) -> Option<PathBuf>;

    /// Returns the workspace root directory, if known.
    fn workspace_root(&self) -> Option<PathBuf> {
        None
    }

    /// Returns the filesystem path of the given file, if known.
    fn file_path(&self, _file_id: FileId) -> Option<PathBuf> {
        None
    }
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

/// Simple implementation of [`FileLoader`] backed by a `HashMap`.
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
                    info: file.info(db),
                    contents: Some(file.contents(db).clone()),
                },
            );
        }
    }
}

#[cfg(test)]
impl FileLoader for SimpleFileLoader {
    fn repository_id(&self, file_id: FileId) -> String {
        self.resolve_file_label(file_id)
            .and_then(|label| Some(label.split_once("//")?.0.trim_start_matches('@').to_owned()))
            .unwrap_or_default()
    }

    fn resolve_path(&self, path: &str, _from: FileId) -> anyhow::Result<Option<ResolvedPath>> {
        Ok(self.0.get(path).map(|_| ResolvedPath::Source {
            path: PathBuf::from(path),
        }))
    }

    fn load_file(&self, path: &str, _from: FileId) -> anyhow::Result<Option<LoadFileResult>> {
        Ok(self.0.get(path).map(|res| res.clone()))
    }

    fn list_load_candidates(
        &self,
        _path: &str,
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
                let pkg = key.split_once("//")?.1.split(':').next()?;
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

    fn workspace_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/workspace"))
    }

    fn file_path(&self, file_id: FileId) -> Option<PathBuf> {
        self.0.iter().find_map(|entry| {
            if entry.value().file_id == file_id {
                let key = entry.key();
                if key.starts_with('/') {
                    Some(PathBuf::from(key))
                } else {
                    Some(PathBuf::from("/workspace").join(key.trim_start_matches("//:")))
                }
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod inference_tests;

#[cfg(test)]
mod type_explanation_tests;
