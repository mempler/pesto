//! Migrate committed results across edits to existing Salsa inputs.
//! Edges use input handles. Never inspect a tracked value from an old revision.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use parking_lot::Mutex;
use pesto_bazel::APIContext;
use pesto_common::File;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use super::CancelGuard;
use super::GlobalContext;
use super::InferenceMemo;
use super::SharedState;
use super::TyContext;
use super::bindings::BindingChange;
use super::bindings::Bindings;
use crate::Db;
use crate::Name;
use crate::def::ExprId;
use crate::def::Function;
use crate::def::scope::FunctionDef;
use crate::typeck::Ty;
use crate::typeck::TyKind;
use crate::typeck::builtins;
use crate::typeck::intrinsics;

/// The edge is shared by all loads between these files, across both writers.
/// Reserve Whole for dependencies that really do inspect the entire file.
enum Read {
    Symbols(FxHashMap<Name, Access>),
    Whole,
    // A cached specialization may refer back to its caller's argument types.
    Caller(Vec<Name>),
}

/// A name can be read in different ways by the two writers. Retain the
/// most restrictive observation for that name without poisoning its peers.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Access {
    Stable,
    // Reuse across edits to the importer only. A change to the source
    // must recheck this name even if other exports there remain stable.
    SourceOwned,
    // E.g. an imported constructor can embed an ID from the importing file.
    Opaque,
}

impl Access {
    fn function(tracked: bool) -> Self {
        if tracked {
            Self::Stable
        } else {
            Self::SourceOwned
        }
    }

    fn verified(tracked: bool) -> Self {
        if tracked { Self::Stable } else { Self::Opaque }
    }
}

impl Read {
    fn unaffected(&self, change: Option<&BindingChange>) -> bool {
        let (Self::Symbols(names), Some(change)) = (self, change) else {
            return false;
        };
        !names.is_empty()
            && names
                .iter()
                .all(|(name, kind)| *kind == Access::Stable && change.unchanged(name))
    }
}

type Changes = FxHashMap<File, BindingChange>;

/// Both writers and speculative child contexts contribute edges. Recording
/// an extra edge on unwind is safe and costs at most an extra invalidation.
#[derive(Default)]
pub(super) struct Dependencies {
    readers: FxHashMap<File, FxHashMap<File, Read>>,
    bindings: FxHashMap<File, Arc<Bindings>>,
    routes: FxHashMap<File, FxHashMap<Box<str>, File>>,
    opaque_calls: FxHashMap<File, FxHashSet<ExprId>>,
    retry: FxHashSet<File>,
    missing: FxHashMap<Arc<Path>, FxHashSet<File>>,
}

impl Dependencies {
    fn access(&mut self, reader: File, input: File) -> &mut Read {
        self.readers
            .entry(input)
            .or_default()
            .entry(reader)
            .or_insert_with(|| Read::Symbols(FxHashMap::default()))
    }

    fn route(&self, file: File, path: &str) -> Option<File> {
        self.routes.get(&file)?.get(path).copied()
    }

    // A file with only opaque exports has nothing to migrate. Compare its
    // load topology only when this could save other bindings in a reader.
    // In particular, leave a rule with a simple forwarding module lazy.
    fn needs_comparison(&self, file: File, old: &Bindings) -> bool {
        old.has_candidates()
            || self.readers.get(&file).is_some_and(|readers| {
                readers.iter().any(|(reader, access)| {
                    matches!(access, Read::Symbols(names) if !names.is_empty())
                        && self
                            .bindings
                            .get(reader)
                            .is_some_and(|b| b.can_keep_siblings())
                })
            })
    }

    fn validate_routes(&self, file: File, change: &mut BindingChange) {
        // Resolving a path is insufficient. An opaque imported constructor
        // (e.g. struct) can embed an expression ID from the importing file.
        let missing = change.affected_imports(|path, remote| {
            let access = self
                .route(file, path)
                .and_then(|input| self.readers.get(&input)?.get(&file));
            match access {
                Some(Read::Symbols(names)) => !matches!(
                    names.get(remote),
                    Some(Access::Stable | Access::SourceOwned)
                ),
                _ => true,
            }
        });
        change.revoke(missing);
        if let Some(sites) = self.opaque_calls.get(&file) {
            change.revoke_opaque_calls(sites);
        }
    }

    // Only thin a proof. A later edge cannot restore a revoked name, even
    // when several edited files reach the same reader in a different order.
    fn propagate(&self, file: File, reader: File, access: &Read, changes: &mut Changes) -> bool {
        let Some(change) = changes.get(&reader) else {
            return false;
        };
        let affected = match access {
            Read::Caller(names) => names.clone(),
            Read::Symbols(names) if !names.is_empty() && changes.contains_key(&file) => {
                let source = &changes[&file];
                let imports = change.affected_imports(|path, remote| {
                    self.route(reader, path) == Some(file)
                        && (names.get(remote) != Some(&Access::Stable) || !source.unchanged(remote))
                });
                // A direct specialization through a re-export may have no
                // corresponding load statement in this reader.
                if imports.is_empty() {
                    changes.remove(&reader);
                    return true;
                }
                imports
            }
            _ => {
                changes.remove(&reader);
                return true;
            }
        };
        changes.get_mut(&reader).unwrap().revoke(affected)
    }

    fn invalidate(
        &mut self,
        edited: &FxHashSet<File>,
        recovered: &[Arc<Path>],
        changes: &mut Changes,
    ) -> FxHashSet<File> {
        // Cycles depend on the entry path. Deferred resolution and transient
        // failures have no stable result to validate on the next revision.
        let mut dirty = std::mem::take(&mut self.retry);
        for path in recovered {
            if let Some(readers) = self.missing.remove(path) {
                dirty.extend(readers);
            }
        }
        for file in &dirty {
            changes.remove(file);
        }
        dirty.extend(edited);
        for (&file, change) in changes.iter_mut() {
            self.validate_routes(file, change);
        }
        let mut pending: Vec<_> = dirty.iter().copied().collect();
        while let Some(file) = pending.pop() {
            if let Some(readers) = self.readers.get(&file) {
                for (&reader, access) in readers {
                    if access.unaffected(changes.get(&file)) {
                        continue;
                    }
                    let first = dirty.insert(reader);
                    // An unedited wrapper has the same lowering. Only the
                    // imported names and their dependents may need revocation.
                    if first
                        && let Some(old) = self.bindings.get(&reader)
                        && old.has_candidates()
                        && let Some(mut change) =
                            BindingChange::new(Arc::clone(old), Arc::clone(old))
                    {
                        self.validate_routes(reader, &mut change);
                        changes.insert(reader, change);
                    }
                    if self.propagate(file, reader, access, changes) || first {
                        pending.push(reader);
                    }
                }
            }
        }
        // A retained body may be read through a warm client without visiting
        // its own file again. Keep its outgoing edges until the next edit.
        let retained: FxHashSet<_> = changes
            .iter()
            .filter_map(|(&file, change)| change.retains_dependencies().then_some(file))
            .collect();
        let retain = |reader: &File| !dirty.contains(reader) || retained.contains(reader);
        self.routes.retain(|file, _| retain(file));
        self.opaque_calls.retain(|file, _| !dirty.contains(file));
        self.readers.retain(|input, readers| {
            readers.retain(|reader, access| {
                if !retain(reader) {
                    return false;
                }
                // Drop only revoked reads. Rechecking can then prove a
                // formerly opaque symbol, while lazy readers keep their edges.
                if let Read::Symbols(names) = access
                    && dirty.contains(input)
                    && dirty.contains(reader)
                {
                    names.retain(|name, kind| {
                        *kind == Access::Stable
                            && changes
                                .get(input)
                                .is_some_and(|change| change.unchanged(name))
                    });
                    return !names.is_empty();
                }
                if let Read::Caller(names) = access
                    && let Some(change) = changes.get(reader)
                {
                    names.retain(|name| change.unchanged(name));
                    return !names.is_empty();
                }
                true
            });
            !readers.is_empty()
        });
        self.missing.retain(|_, readers| {
            readers.retain(|reader| !dirty.contains(reader));
            !readers.is_empty()
        });
        for file in edited {
            if let Some(change) = changes.get(file) {
                self.bindings.insert(*file, Arc::clone(&change.after));
            } else {
                self.bindings.remove(file);
            }
        }
        dirty
    }
}

impl TyContext<'_> {
    pub(crate) fn remember_bindings(&self, file: File) {
        self.bindings(file);
    }

    fn bindings(&self, file: File) -> Arc<Bindings> {
        let graph = &self.shared_state.dependencies;
        if let Some(old) = graph.lock().bindings.get(&file) {
            return Arc::clone(old);
        }
        let bindings = Arc::new(Bindings::collect(self.db, file));
        Arc::clone(graph.lock().bindings.entry(file).or_insert(bindings))
    }

    /// Dynamic dispatch may construct a type containing a call-site ID.
    /// Include speculative invocations in both writers, even if a different
    /// invocation of the very same parameter resolved to a named function.
    pub(crate) fn record_dispatch(&self, file: File, expr: ExprId, callee: &Ty) {
        let opaque = match callee.kind() {
            TyKind::Function(FunctionDef::Def { .. })
            | TyKind::Unknown
            | TyKind::Any
            | TyKind::Unbound => false,
            TyKind::Union(items) => items
                .iter()
                .any(|ty| !matches!(ty.kind(), TyKind::Function(FunctionDef::Def { .. }))),
            _ => true,
        };
        if opaque && file.api_context(self.db) == APIContext::Bzl {
            self.shared_state
                .dependencies
                .lock()
                .opaque_calls
                .entry(file)
                .or_default()
                .insert(expr);
        }
    }

    pub(crate) fn record_symbol(&self, file: File, input: File, name: Name, ty: &Ty) {
        let bindings = self.bindings(input);
        let kind = match ty.kind() {
            TyKind::Function(FunctionDef::Def { func }) => {
                Access::function(bindings.matches_function(&name, *func))
            }
            TyKind::Int(Some(_))
            | TyKind::String(Some(_))
            | TyKind::Bool(Some(_))
            | TyKind::None
            | TyKind::List(_)
            | TyKind::Tuple(_)
                if bindings.matches(&name, ty) =>
            {
                Access::Stable
            }
            TyKind::Int(_)
            | TyKind::String(_)
            | TyKind::Bool(_)
            | TyKind::None
            | TyKind::Float
            | TyKind::Bytes
            | TyKind::List(_)
            | TyKind::Tuple(_)
            | TyKind::Dict(..)
            | TyKind::Struct(_) => Access::SourceOwned,
            _ => Access::Opaque,
        };
        self.record_read(file, input, name, kind);
    }

    pub(crate) fn record_reexport(&self, file: File, input: File, name: Name) {
        let tracked = self.bindings(input).reexports(&name);
        self.record_read(file, input, name, Access::verified(tracked));
    }

    pub(crate) fn record_variable(&self, file: File, input: File, name: Name) {
        let tracked = self.bindings(input).is_alias(&name);
        self.record_read(file, input, name, Access::verified(tracked));
    }

    pub(crate) fn record_function(&self, file: File, input: File, name: Name, func: Function) {
        let tracked = self.bindings(input).matches_function(&name, func);
        self.record_read(file, input, name, Access::function(tracked));
    }

    fn record_read(&self, file: File, input: File, name: Name, kind: Access) {
        let mut deps = self.shared_state.dependencies.lock();
        let access = deps.access(file, input);
        match access {
            Read::Symbols(names) => {
                let current = names.entry(name).or_insert(kind);
                *current = (*current).max(kind);
            }
            Read::Caller(_) => *access = Read::Whole,
            Read::Whole => {}
        }
    }

    pub(crate) fn depend_on_file(&self, file: File, input: File) {
        let mut deps = self.shared_state.dependencies.lock();
        let access = deps.access(file, input);
        *access = Read::Whole;
    }

    /// MODULE builtins and extension checks can inspect any definition.
    pub fn load_dependency(&self, file: File, path: &str) -> anyhow::Result<Option<File>> {
        let result = self.load_module(file, path)?;
        if let Some(input) = result {
            self.depend_on_file(file, input);
        }
        Ok(result)
    }

    pub(crate) fn load_module(&self, file: File, path: &str) -> anyhow::Result<Option<File>> {
        let result = self.db.load_file(path, file.id(self.db));
        let mut deps = self.shared_state.dependencies.lock();
        match &result {
            Ok(Some(input)) => {
                deps.access(file, *input);
                let routes = deps.routes.entry(file).or_default();
                if !routes.contains_key(path) {
                    routes.insert(path.into(), *input);
                }
            }
            Err(error)
                if let Some(missing) = error.downcast_ref::<pesto_common::MissingModule>() =>
            {
                deps.missing
                    .entry(missing.path.as_path().into())
                    .or_default()
                    .insert(file);
            }
            Ok(None) | Err(_) => {
                deps.retry.insert(file);
            }
        }
        result
    }

    /// The caller depends on the selected body. The definition's shape
    /// cache can in turn contain caller-owned types from any argument.
    pub(crate) fn link_specialization(&self, caller: File, func: Function) {
        let input = func.file(self.db);
        if caller != input {
            let name = func.name(self.db);
            self.record_function(caller, input, name.clone(), func);
            let mut deps = self.shared_state.dependencies.lock();
            let edge = deps.access(input, caller);
            match edge {
                Read::Symbols(names) if names.is_empty() => *edge = Read::Caller(vec![name]),
                Read::Symbols(_) => *edge = Read::Whole,
                Read::Caller(names) if !names.contains(&name) => names.push(name),
                _ => {}
            }
        }
    }

    pub(crate) fn retry_cycle(&self, file: File) {
        self.shared_state.dependencies.lock().retry.insert(file);
    }
}

impl SharedState {
    pub(super) fn clear_memos(&self) {
        *self.primary.lock() = InferenceMemo::default();
        if let Some(interactive) = self.interactive.get() {
            *interactive.lock() = InferenceMemo::default();
        }
        *self.dependencies.lock() = Default::default();
        self.shapes.lock().clear();
    }
}

/// Validate once on a worker before either writer can use retained types.
/// No file lookup runs on the coordinator or under a writer or graph lock.
pub(super) struct Validation {
    ready: AtomicBool,
    edited: FxHashSet<File>,
    prelude: Option<File>,
}

impl Validation {
    pub(super) fn ensure_ready(&self, gcx: &GlobalContext, db: &dyn Db) {
        if self.ready.load(Ordering::Acquire) {
            return;
        }
        let state = &gcx.shared_state;
        let _transition = gcx.lock(&state.transition);
        gcx.check_request();
        if self.ready.load(Ordering::Relaxed) {
            return;
        }
        let (candidates, mut missing) = {
            let deps = state.dependencies.lock();
            let candidates = self
                .edited
                .iter()
                .filter_map(|file| {
                    let old = deps.bindings.get(file)?;
                    deps.needs_comparison(*file, old)
                        .then(|| (*file, Arc::clone(old)))
                })
                .collect::<Vec<_>>();
            (candidates, deps.missing.keys().cloned().collect::<Vec<_>>())
        };
        // Generated files can appear without a watcher notification.
        missing.retain(|path| {
            gcx.check_request();
            !matches!(path.try_exists(), Ok(false))
        });
        let mut changes = Changes::default();
        for (file, before) in candidates {
            gcx.check_request();
            let after = Arc::new(Bindings::collect(db, file));
            if let Some(change) = BindingChange::new(before, after) {
                changes.insert(file, change);
            }
        }

        // Builtins still contain tracked handles. User functions resolve
        // their metadata from the owning module on demand.
        builtins::builtin_globals(db);
        builtins::builtin_types(db);
        builtins::common_attributes_query(db);
        intrinsics::intrinsic_functions(db);
        intrinsics::intrinsic_types(db);
        crate::typeck::fallback_label_type(db);
        gcx.check_request();
        // No DB calls or cancellation points after this point. Either both
        // writers see the entire transition, or the next request retries it.
        let dirty = state
            .dependencies
            .lock()
            .invalidate(&self.edited, &missing, &mut changes);
        if self.prelude.is_some_and(|file| dirty.contains(&file)) {
            state.clear_memos();
        } else if !dirty.is_empty() {
            let stable: FxHashSet<_> = changes
                .values()
                .flat_map(BindingChange::stable_functions)
                .collect();
            let keep = |func: Function| !dirty.contains(&func.file) || stable.contains(&func);
            state.primary.lock().invalidate(&dirty, &changes, keep);
            if let Some(memo) = state.interactive.get() {
                memo.lock().invalidate(&dirty, &changes, keep);
            }
            state.shapes.lock().retain(|def, entries| {
                entries.retain(|key| key.strong_count() > 0);
                keep(*def) && !entries.is_empty()
            });
        }
        self.ready.store(true, Ordering::Release);
    }
}

impl CancelGuard<'_> {
    /// Only for a batch of content changes. Identity, mapping, prelude
    /// configuration and builtin changes require a fresh context instead.
    #[must_use]
    pub fn next_revision_after_edits(
        &self,
        edited: &[File],
        prelude: Option<File>,
    ) -> GlobalContext {
        let mut next = self.gcx.next_revision();
        let shared = &self.gcx.shared_state;
        let _transition = shared.transition.lock();
        if shared.cancellations.load() != 1 {
            return next;
        }

        // Drain writers separately with admission closed. No old snapshot
        // can publish to the new revision. Unwound writers leave empty memos.
        let state = Arc::get_mut(&mut next.shared_state).expect("new revision is private");
        // Several edits may arrive before a worker can validate the first.
        let mut pending: FxHashSet<File> = edited.iter().copied().collect();
        if let Some(previous) = &shared.validation
            && !previous.ready.load(Ordering::Acquire)
        {
            pending.extend(&previous.edited);
        }
        state.validation = Some(Validation {
            ready: AtomicBool::new(false),
            prelude,
            edited: pending,
        });
        *state.primary.get_mut() = std::mem::take(&mut *shared.primary.lock());
        if let Some(memo) = shared.interactive.get() {
            state
                .interactive
                .get_or_init(|| Mutex::new(std::mem::take(&mut *memo.lock())));
        }
        *state.dependencies.get_mut() = std::mem::take(&mut *shared.dependencies.lock());
        *state.shapes.get_mut() = std::mem::take(&mut *shared.shapes.lock());
        next
    }
}

impl InferenceMemo {
    fn invalidate(
        &mut self,
        dirty: &FxHashSet<File>,
        changes: &Changes,
        keep: impl Fn(Function) -> bool,
    ) {
        let Self {
            files,
            resolved_load_stmts,
            type_of_load_item,
            specialized_func_ret_ty,
            fallback_shapes,
        } = self;
        for file in dirty {
            if let Some(previous) = files.remove(file)
                && let Some(change) = changes.get(file)
            {
                change.reuse(&previous, files.entry(*file).or_default());
            }
        }
        resolved_load_stmts.retain(|id, _| !dirty.contains(&id.file));
        type_of_load_item.retain(|id, _| !dirty.contains(&id.file));
        specialized_func_ret_ty.retain(|key, _| keep(key.0));
        fallback_shapes.retain(|func, _| keep(*func));
    }
}
