//! Syntax is indexed once per edited file. Schema-dependent proofs are lazy so
//! listing targets never needs to evaluate the workspace's Starlark modules.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use pesto_bazel::APIContext;
use pesto_common::Db as _;
use pesto_common::Diagnostics;
use pesto_common::FileId;
use pesto_common::parse;
use pesto_hir::Semantics;
use pesto_syntax::TextRange;
use pesto_syntax::ast;
use pesto_syntax::ast::AstNode;
use pesto_syntax::ast::AstToken;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::BuildFileTargets;
use super::BuildTargetInfo;
use super::ReferenceScan;
use super::TargetRefKind;
use super::TargetReference;
use super::parse_workspace_label;
use crate::Analysis;
use crate::AnalysisSnapshot;
use crate::Cancellable;
use crate::Database;
use crate::FilePosition;
use crate::Location;

#[derive(Clone, Debug)]
pub struct WorkspaceTarget {
    pub repository: String,
    pub package: String,
    pub name: String,
    pub rule_kind: Option<String>,
    pub declaration: Option<Location>,
    pub confirmed: bool,
}

#[derive(Default, Debug)]
pub struct TargetPage {
    pub packages: Vec<String>,
    pub targets: Vec<WorkspaceTarget>,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
    repository: String,
    package: String,
    name: String,
}

impl Key {
    fn new(repository: &str, package: &str, name: &str) -> Self {
        Self {
            repository: repository.to_owned(),
            package: package.to_owned(),
            name: name.to_owned(),
        }
    }

    fn indirect(db: &Database, from: &str, package: &str, label: &str) -> Option<(Self, bool)> {
        let (repository, local, unmapped) = if label.starts_with('@') {
            let (prefix, _) = label.split_once("//")?;
            let local = &label[prefix.len()..];
            let apparent = prefix.trim_start_matches('@');
            if apparent.is_empty() || prefix.starts_with("@@") {
                (apparent.to_owned(), local, false)
            } else if let Some(repo) = db.loader.canonical_repository_id(from, apparent) {
                (repo, local, false)
            } else {
                (apparent.to_owned(), local, true)
            }
        } else {
            (from.to_owned(), label, false)
        };
        let (package, name) = super::label_in_build(local, package)?;
        Some((
            Self {
                repository,
                package,
                name,
            },
            unmapped,
        ))
    }

    fn from_query(label: &str) -> Option<Self> {
        let label = label
            .strip_prefix("@@")
            .or_else(|| label.strip_prefix('@'))
            .unwrap_or(label);
        if !label.starts_with("//") {
            return None;
        }
        let (package, name) = parse_workspace_label(label, "")?;
        Some(Self {
            repository: String::new(),
            package,
            name,
        })
    }
}

/// Keep query evidence separate from workspace syntax. Snapshots retain the
/// query result they were created with, even across a query refresh.
#[derive(Clone, Default)]
pub(crate) struct QueryTargets {
    #[expect(clippy::rc_buffer)]
    pub(crate) labels: Arc<Vec<String>>,
    keys: BTreeSet<Key>,
}

impl From<Vec<String>> for QueryTargets {
    fn from(labels: Vec<String>) -> Self {
        let keys = labels.iter().filter_map(|s| Key::from_query(s)).collect();
        Self {
            labels: Arc::new(labels),
            keys,
        }
    }
}

impl QueryTargets {
    pub(crate) fn invalidate(&mut self, packages: &BTreeSet<String>) {
        self.keys.retain(|key| !packages.contains(&key.package));
        Arc::make_mut(&mut self.labels).retain(|label| {
            Key::from_query(label).is_none_or(|key| !packages.contains(&key.package))
        });
    }
}

#[derive(Clone)]
enum Candidate {
    Literal(TargetReference),
    Indirect(FileId),
    UnmappedAlias(FileId),
}

impl Candidate {
    fn file_id(&self) -> FileId {
        match self {
            Self::Literal(r) => r.file_id,
            Self::Indirect(id) | Self::UnmappedAlias(id) => *id,
        }
    }
}

#[derive(Default)]
struct FileData {
    repository: String,
    package: Option<String>,
    visibility_inputs: FxHashSet<String>,
    build: Option<Arc<BuildFileTargets>>,
    incomplete: bool,
    touched: FxHashSet<Key>,
    loads: FxHashSet<String>,
}

#[derive(Default)]
struct Contribution {
    data: FileData,
    declarations: Vec<(Key, usize)>,
    candidates: Vec<(Key, Candidate)>,
    loads: Vec<(String, TextRange)>,
}

impl Contribution {
    fn collect(db: &Database, id: FileId) -> Option<Self> {
        let file = db.get_file(id)?;
        let context = file.api_context(db);
        if file.is_external(db) || !context.is_starlark() {
            return None;
        }
        let mut result = Self::default();
        let root = parse(db, file).syntax(db);
        let repository = db.loader.repository_id(id);
        let is_build = context == APIContext::Build;
        let mut package = String::new();
        if is_build {
            let resolved = db.resolve_build_file(id);
            result.data.incomplete = resolved.is_none();
            package = resolved.unwrap_or_default();
            result.data.package = Some(package.clone());
            if let Some(build) = super::parse_targets(db, id, &package, &mut result.data.incomplete)
            {
                for (i, target) in build.targets.iter().enumerate() {
                    let key = Key::new(&repository, &package, &target.name);
                    result.declarations.push((key, i));
                }
                result.data.build = Some(Arc::new(build));
            }
        }
        let labels = matches!(
            context,
            APIContext::Build | APIContext::Bzl | APIContext::Scl
        );
        if labels && !parse::accumulated::<Diagnostics>(db, file).is_empty() {
            result.data.incomplete = true;
        }

        for node in root.descendants() {
            if let Some(stmt) = ast::LoadStmt::cast(node.clone())
                && let Some(token) = stmt.module().and_then(|module| module.name())
                && let Some(string) = ast::String::cast(token)
                && let Some((path, range)) = string.value_and_range()
            {
                result.loads.push((module_name(&path).to_owned(), range));
            }
            if labels
                && let Some(lit) = ast::LiteralExpr::cast(node)
                && let ast::LiteralKind::String(token) = lit.kind()
                && let Some((value, range)) = token.value_and_range()
            {
                for label in super::indirect_references(&value) {
                    if let Some((key, unmapped)) = Key::indirect(db, &repository, &package, label) {
                        let candidate = if unmapped {
                            Candidate::UnmappedAlias(id)
                        } else {
                            Candidate::Indirect(id)
                        };
                        result.candidates.push((key, candidate));
                    }
                }
                if !is_build && !value.starts_with("//") {
                    continue;
                }
                let Some((pkg, name)) = super::label_in_build(&value, &package) else {
                    continue;
                };
                let kind = if value.starts_with(':') {
                    TargetRefKind::ColonRelative
                } else if !value.starts_with("//") {
                    TargetRefKind::BareRelative
                } else if value.contains(':') {
                    TargetRefKind::ExplicitPackage { pkg: pkg.clone() }
                } else {
                    TargetRefKind::ImplicitPackage { pkg: pkg.clone() }
                };
                let reference = TargetReference {
                    file_id: id,
                    range,
                    kind,
                };
                result.candidates.push((
                    Key {
                        repository: repository.clone(),
                        package: pkg,
                        name,
                    },
                    Candidate::Literal(reference),
                ));
            }
        }
        result.data.repository = repository;
        Some(result)
    }
}

#[derive(Default)]
struct Entry {
    declarations: Vec<(FileId, usize)>,
    candidates: Vec<Candidate>,
}

#[derive(Default)]
struct State {
    dirty: FxHashSet<FileId>,
    files: FxHashMap<FileId, FileData>,
    visibility_readers: FxHashMap<(String, String), FxHashSet<FileId>>,
    visibility_dirty: FxHashSet<FileId>,
    entries: FxHashMap<Key, Entry>,
    declared: BTreeSet<Key>,
    loads: FxHashMap<String, Vec<Location>>,
    proofs: FxHashMap<Key, ReferenceScan>,
    generation: u64,
    #[cfg(test)]
    rebuilds: usize,
}

impl State {
    fn replace(&mut self, id: FileId, next: Option<Contribution>) {
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        if let Some(old) = self.files.remove(&id) {
            for package in old.visibility_inputs {
                let key = (old.repository.clone(), package);
                if let Some(readers) = self.visibility_readers.get_mut(&key) {
                    readers.remove(&id);
                    if readers.is_empty() {
                        self.visibility_readers.remove(&key);
                    }
                }
            }
            self.visibility_dirty.remove(&id);
            for key in old.touched {
                let Some(entry) = self.entries.get_mut(&key) else {
                    continue;
                };
                entry.candidates.retain(|c| c.file_id() != id);
                entry.declarations.retain(|(file, _)| *file != id);
                if entry.declarations.is_empty() {
                    self.declared.remove(&key);
                    if entry.candidates.is_empty() {
                        self.entries.remove(&key);
                    }
                }
            }
            for module in old.loads {
                if let Some(loads) = self.loads.get_mut(&module) {
                    loads.retain(|location| location.file_id != id);
                    if loads.is_empty() {
                        self.loads.remove(&module);
                    }
                }
            }
        }

        if let Some(mut next) = next {
            for (key, position) in next.declarations {
                self.declared.insert(key.clone());
                next.data.touched.insert(key.clone());
                self.entries
                    .entry(key)
                    .or_default()
                    .declarations
                    .push((id, position));
            }
            for (key, candidate) in next.candidates {
                next.data.touched.insert(key.clone());
                self.entries
                    .entry(key)
                    .or_default()
                    .candidates
                    .push(candidate);
            }
            for (module, range) in next.loads {
                next.data.loads.insert(module.clone());
                self.loads
                    .entry(module)
                    .or_default()
                    .push(Location { file_id: id, range });
            }
            self.files.insert(id, next.data);
        }
    }

    fn build(&self, id: FileId) -> Option<&BuildFileTargets> {
        self.files.get(&id)?.build.as_deref()
    }

    fn key(&self, from: FileId, package: &str, name: &str) -> Option<Key> {
        Some(Key::new(&self.files.get(&from)?.repository, package, name))
    }

    fn declaration(&self, key: &Key) -> Option<&BuildTargetInfo> {
        let &(id, position) = self.entries.get(key)?.declarations.iter().min()?;
        self.build(id)?.targets.get(position)
    }

    fn target(&self, db: &Database, key: &Key) -> Option<WorkspaceTarget> {
        let confirmed = db.all_workspace_targets.keys.contains(key);
        let declaration = self.declaration(key);
        if declaration.is_none() && !confirmed {
            return None;
        }
        Some(WorkspaceTarget {
            repository: key.repository.clone(),
            package: key.package.clone(),
            name: key.name.clone(),
            rule_kind: declaration.map(|d| d.rule_kind.clone()),
            declaration: declaration.map(|d| Location {
                file_id: d.file_id,
                range: d.name_range,
            }),
            confirmed,
        })
    }

    fn keys<'a>(&'a self, db: &'a Database, repository: &'a str) -> impl Iterator<Item = &'a Key> {
        self.declared
            .union(&db.all_workspace_targets.keys)
            .filter(move |key| key.repository == repository)
    }
}

#[derive(Default)]
pub(crate) struct WorkspaceIndex {
    state: Mutex<State>,
    builder: Mutex<()>,
}

impl WorkspaceIndex {
    // Visibility checks read packages even if the requested targets are
    // absent. Only actual visibility lookups create these dependencies.
    pub(crate) fn checked_visibility(&self, reader: FileId, packages: FxHashSet<String>) {
        let mut state = self.lock();
        state.visibility_dirty.remove(&reader);
        let Some(data) = state.files.get_mut(&reader) else {
            return;
        };
        let repository = data.repository.clone();
        let added: Vec<_> = packages
            .difference(&data.visibility_inputs)
            .cloned()
            .collect();
        data.visibility_inputs = packages;
        for package in added {
            state
                .visibility_readers
                .entry((repository.clone(), package))
                .or_default()
                .insert(reader);
        }
    }

    pub(crate) fn filter_visibility(&self, files: &mut Vec<FileId>) {
        let state = self.lock();
        files.retain(|id| !state.visibility_dirty.contains(id));
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Do not hold the state lock during Salsa reads or loader calls. Pending
    /// IDs stay dirty if Salsa cancels the build. An edit replaces declarations,
    /// reference candidates and reverse loads in a single critical section.
    fn read(&self, db: &Database) -> MutexGuard<'_, State> {
        let state = self.lock();
        if state.dirty.is_empty() {
            return state;
        }
        drop(state);
        let _builder = self
            .builder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let state = self.lock();
            if state.dirty.is_empty() {
                return state;
            }
            let pending = state.dirty.iter().copied().collect::<Vec<_>>();
            drop(state);
            for id in pending {
                let data = Contribution::collect(db, id);
                let mut state = self.lock();
                state.replace(id, data);
                state.dirty.remove(&id);
            }
        }
    }

    pub(crate) fn mark_dirty(&self, id: FileId) {
        let mut state = self.lock();
        // The last indexed package identity is stable for content edits.
        // Creation, removal and repository changes already invalidate all checks.
        if let Some(data) = state.files.get(&id)
            && let Some(package) = &data.package
            && let Some(readers) = state
                .visibility_readers
                .get(&(data.repository.clone(), package.clone()))
        {
            let readers: Vec<_> = readers.iter().copied().collect();
            state.visibility_dirty.extend(readers);
        }
        state.dirty.insert(id);
        state.proofs.clear();
        state.generation += 1;
    }

    pub(crate) fn invalidate_proofs(&self) {
        let mut state = self.lock();
        state.proofs.clear();
        state.generation += 1;
    }

    #[cfg(test)]
    pub(crate) fn rebuild_count(&self) -> usize {
        self.lock().rebuilds
    }

    pub(super) fn build(&self, db: &Database, id: FileId) -> Option<Arc<BuildFileTargets>> {
        self.read(db).files.get(&id)?.build.clone()
    }

    pub(super) fn find(
        &self,
        db: &Database,
        from: FileId,
        package: &str,
        name: &str,
    ) -> Option<(BuildTargetInfo, super::Visibility)> {
        let state = self.read(db);
        let key = state.key(from, package, name)?;
        let target = state.declaration(&key)?;
        let build = state.build(target.file_id)?;
        Some((
            target.clone(),
            super::effective_visibility(target, &build.default_visibility).clone(),
        ))
    }

    pub(super) fn contains(&self, db: &Database, from: FileId, package: &str, name: &str) -> bool {
        let state = self.read(db);
        state.key(from, package, name).is_some_and(|key| {
            db.all_workspace_targets.keys.contains(&key) || state.declared.contains(&key)
        })
    }

    /// Visit each completion candidate once without copying every workspace
    /// label. The visitor runs under the index lock and must not query Salsa.
    pub(crate) fn for_each_label(
        &self,
        db: &Database,
        from: FileId,
        package: Option<&str>,
        mut visit: impl FnMut(&str, &str, Option<&BuildTargetInfo>),
    ) {
        let repository = db.loader.repository_id(from);
        let state = self.read(db);
        // Keys sort by repository, package, then target. A colon limits the
        // search to one contiguous run, even in a very large workspace.
        let first = Key::new(&repository, package.unwrap_or_default(), "");
        let matches =
            |key: &&Key| key.repository == repository && package.is_none_or(|p| p == key.package);
        for key in state.declared.range(&first..).take_while(matches) {
            let info = package.and_then(|_| state.declaration(key));
            visit(&key.package, &key.name, info);
        }
        for key in db
            .all_workspace_targets
            .keys
            .range(&first..)
            .take_while(matches)
        {
            if !state.declared.contains(key) {
                visit(&key.package, &key.name, None);
            }
        }
    }

    pub(super) fn references(
        &self,
        db: &Database,
        from: FileId,
        package: &str,
        name: &str,
    ) -> ReferenceScan {
        let state = self.read(db);
        let Some(key) = state.key(from, package, name) else {
            return ReferenceScan::default();
        };
        if let Some(scan) = state.proofs.get(&key) {
            return scan.clone();
        }
        let Some(entry) = state.entries.get(&key) else {
            return ReferenceScan::default();
        };
        let mut scan = ReferenceScan::default();
        // Bazel may suffix a module name with + or ~version in a canonical
        // repository name. An unmapped apparent name might refer to it.
        if let Some((module, _)) = key.repository.split_once(['+', '~'])
            && let Some(alias) = state.entries.get(&Key::new(module, package, name))
        {
            scan.ambiguous = alias
                .candidates
                .iter()
                .any(|c| matches!(c, Candidate::UnmappedAlias(_)));
        }
        for &(id, position) in &entry.declarations {
            if let Some(build) = state.build(id) {
                let target = &build.targets[position];
                scan.ambiguous |= target.rule_kind == "exports_files";
                scan.known.push(TargetReference {
                    file_id: id,
                    range: target.name_range,
                    kind: TargetRefKind::DeclarationName,
                });
            }
        }
        let candidates = entry.candidates.clone();
        let generation = state.generation;
        drop(state);

        // A custom rule may declare a string attribute called "data". Resolve
        // the schema only for matching literals, outside the index lock.
        for candidate in candidates {
            match candidate {
                Candidate::Indirect(_) | Candidate::UnmappedAlias(_) => scan.ambiguous = true,
                Candidate::Literal(reference) => scan.classify(db, reference),
            }
        }
        scan.known
            .sort_by_key(|r| (r.file_id, r.range.start(), r.range.end()));
        scan.known
            .dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range);
        let mut state = self.lock();
        if generation == state.generation {
            state.proofs.insert(key, scan.clone());
        }
        scan
    }

    /// The spelling of a load may vary with repository mappings and package
    /// boundaries. Narrow by module filename, then let semantics resolve it.
    pub(crate) fn importers(&self, db: &Database, file_id: FileId) -> Vec<Location> {
        let label = db.resolve_file_label(file_id);
        let state = self.read(db);
        let mut candidates = if let Some(label) = label {
            state
                .loads
                .get(module_name(&label))
                .cloned()
                .unwrap_or_default()
        } else {
            state.loads.values().flatten().cloned().collect()
        };
        drop(state);
        let sema = Semantics::new(db);
        candidates.retain(|candidate| {
            let Some(file) = db.get_file(candidate.file_id) else {
                return false;
            };
            let root = parse(db, file).syntax(db);
            let Some(stmt) = root
                .token_at_offset(candidate.range.start())
                .right_biased()
                .and_then(|token| token.parent_ancestors().find_map(ast::LoadStmt::cast))
            else {
                return false;
            };
            sema.resolve_load_stmt(file, &stmt)
                .is_some_and(|resolved| resolved.id(db) == file_id)
        });
        candidates.sort_by_key(|item| (item.file_id, item.range.start()));
        candidates
    }
}

fn module_name(path: &str) -> &str {
    path.rsplit(['/', ':']).next().unwrap_or(path)
}

impl Analysis {
    /// Replace Bazel's evidence for these main-repository packages only.
    pub fn replace_package_targets(&mut self, packages: &[String], targets: Vec<String>) {
        let packages = packages.iter().cloned().collect();
        let query = Arc::make_mut(&mut self.db.all_workspace_targets);
        query.invalidate(&packages);
        let labels = Arc::make_mut(&mut query.labels);
        for label in targets {
            if let Some(key) = Key::from_query(&label)
                && packages.contains(&key.package)
                && query.keys.insert(key)
            {
                labels.push(label);
            }
        }
    }

    /// Call when workspace roots or repository mappings change.
    pub fn invalidate_workspace_index(&mut self) {
        let index = WorkspaceIndex::default();
        index
            .lock()
            .dirty
            .extend(self.db.files.iter().map(|f| *f.key()));
        self.db.workspace_index = Arc::new(index);
    }
}

impl AnalysisSnapshot {
    /// Return the callee once per rule, even when several attributes use
    /// the same file. Resolve custom schemas only for matching literals.
    pub fn rules_for_file(
        &self,
        repository: &str,
        package: &str,
        name: &str,
    ) -> Cancellable<Vec<Location>> {
        self.query(|db| {
            let key = Key::new(repository, package, name);
            let candidates = {
                let state = db.workspace_index.read(db);
                let Some(entry) = state.entries.get(&key) else {
                    return Vec::new();
                };
                entry.candidates.clone()
            };
            let mut locations: Vec<_> = candidates
                .into_iter()
                .filter_map(|candidate| {
                    let Candidate::Literal(reference) = candidate else {
                        return None;
                    };
                    let file_id = reference.file_id;
                    let file = db.get_file(file_id)?;
                    if file.api_context(db) != APIContext::Build {
                        return None;
                    }
                    let lit = parse(db, file)
                        .syntax(db)
                        .token_at_offset(reference.range.start())
                        .right_biased()
                        .and_then(|token| ast::LiteralExpr::cast(token.parent()?))?;
                    let range = super::attributes::file_rule_range(Some((db, file)), &lit)?;
                    Some(Location { file_id, range })
                })
                .collect();
            locations.sort_unstable_by_key(|loc| (loc.file_id, loc.range.start()));
            locations.dedup();
            locations
        })
    }

    /// With indexing disabled or still loading, check just the owning BUILD
    /// file. Only conventional rule attributes are known without a database.
    pub fn unindexed_file_rule_ranges(text: &str, package: &str, name: &str) -> Vec<TextRange> {
        let module = pesto_syntax::parse_module(text, &mut |_| {});
        let mut ranges: Vec<_> = module
            .syntax()
            .descendants()
            .filter_map(ast::LiteralExpr::cast)
            .filter_map(|lit| {
                let ast::LiteralKind::String(token) = lit.kind() else {
                    return None;
                };
                let (pkg, path) = super::label_in_build(&token.value()?, package)?;
                if pkg != package || path != name {
                    return None;
                }
                super::attributes::file_rule_range(None, &lit)
            })
            .collect();
        ranges.dedup();
        ranges
    }

    /// None lists packages. "*" searches targets across every package of a
    /// single repository. A literal empty package denotes the root package.
    pub fn target_page(
        &self,
        repository: &str,
        package: Option<&str>,
        search: &str,
        offset: usize,
        limit: usize,
    ) -> Cancellable<TargetPage> {
        self.query(|db| {
            let state = db.workspace_index.read(db);
            let search = search.to_lowercase();
            let mut page = TargetPage::default();
            let mut previous = None;
            let window = offset..offset.saturating_add(limit);
            for key in state.keys(db, repository) {
                if let Some(package) = package {
                    if package != "*" && package != key.package {
                        continue;
                    }
                    if !search.is_empty()
                        && !format!("//{}:{}", key.package, key.name)
                            .to_lowercase()
                            .contains(&search)
                        && !state
                            .declaration(key)
                            .is_some_and(|d| d.rule_kind.to_lowercase().contains(&search))
                    {
                        continue;
                    }
                    if window.contains(&page.total)
                        && let Some(target) = state.target(db, key)
                    {
                        page.targets.push(target);
                    }
                } else {
                    if previous == Some(&key.package) {
                        continue;
                    }
                    previous = Some(&key.package);
                    if !search.is_empty() && !key.package.to_lowercase().contains(&search) {
                        continue;
                    }
                    if window.contains(&page.total) {
                        page.packages.push(key.package.clone());
                    }
                }
                page.total += 1;
            }
            page
        })
    }

    pub fn target_repositories(&self) -> Cancellable<Vec<String>> {
        self.query(|db| {
            let state = db.workspace_index.read(db);
            let mut repositories = vec![String::new()];
            for key in &state.declared {
                if repositories.last() != Some(&key.repository) {
                    repositories.push(key.repository.clone());
                }
            }
            repositories
        })
    }

    pub fn workspace_target(
        &self,
        repository: &str,
        package: &str,
        name: &str,
    ) -> Cancellable<Option<WorkspaceTarget>> {
        self.query(|db| {
            db.workspace_index
                .read(db)
                .target(db, &Key::new(repository, package, name))
        })
    }

    pub fn target_at_cursor(&self, pos: FilePosition) -> Cancellable<Option<WorkspaceTarget>> {
        self.query(|db| {
            let repository = db.loader.repository_id(pos.file_id);
            let at_label = super::navigation::label_at_position(db, pos, super::LabelUse::Navigate);
            let state = db.workspace_index.read(db);
            let key = if let Some((package, name, _)) = at_label {
                Key {
                    repository,
                    package,
                    name,
                }
            } else {
                let declaration = state.build(pos.file_id)?.targets.iter().find(|t| {
                    t.rule_kind != "exports_files" && t.call_range.contains_inclusive(pos.pos)
                })?;
                Key::new(&repository, &declaration.package, &declaration.name)
            };
            state.target(db, &key)
        })
    }

    pub fn reverse_loads(&self, file_id: FileId) -> Cancellable<Vec<Location>> {
        self.query(|db| db.workspace_index.importers(db, file_id))
    }

    pub fn target_index_incomplete(&self) -> Cancellable<bool> {
        self.query(|db| {
            db.workspace_index
                .read(db)
                .files
                .values()
                .any(|file| file.incomplete)
        })
    }
}
