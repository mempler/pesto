//! One writer for file checks and scans, plus one for interactive requests.
//! Snapshots select a memo for their entire lifetime. Recursive lookups and
//! imports stay on that memo, including while another worker checks the same file.

use std::cell::Cell;
use std::panic;
use std::panic::UnwindSafe;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crossbeam::atomic::AtomicCell;
use either::Either;
use parking_lot::Mutex;
use parking_lot::MutexGuard;
use pesto_common::Diagnostic;
use pesto_common::File;
use pesto_common::InFile;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use super::Ty;
use super::metrics;
use super::termination;
use crate::Db;
use crate::Name;
use crate::def::ExprId;
use crate::def::Function;
use crate::def::LoadItemId;
use crate::def::LoadStmt;
use crate::def::ParamId;
use crate::def::StmtId;
use crate::def::codeflow::FlowNodeId;
use crate::def::scope::ExecutionScopeId;
use crate::typeck::intrinsics::Intrinsics;
use crate::typeck::intrinsics::intrinsic_types;

mod bindings;
mod bodies;
mod constants;
mod inputs;
mod invalidation;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileExprId {
    pub file: File,
    pub expr: ExprId,
}

impl FileExprId {
    pub(super) fn new(file: File, expr: ExprId) -> Self {
        Self { file, expr }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileParamId {
    pub(crate) file: File,
    pub(crate) param: ParamId,
}

impl FileParamId {
    pub(super) fn new(file: File, param: ParamId) -> Self {
        Self { file, param }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileLoadStmt {
    pub(crate) file: File,
    pub(crate) load_stmt: LoadStmt,
}

impl FileLoadStmt {
    pub(super) fn new(file: File, load_stmt: LoadStmt) -> Self {
        Self { file, load_stmt }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileLoadItemId {
    pub(crate) file: File,
    pub(crate) load_item: LoadItemId,
}

impl FileLoadItemId {
    pub(super) fn new(file: File, load_item: LoadItemId) -> Self {
        Self { file, load_item }
    }
}

#[derive(Debug)]
pub enum Cancelled {
    Salsa(salsa::Cancelled),
    Typecheck(TypecheckCancelled),
}

impl Cancelled {
    pub fn catch<F, T>(f: F) -> Result<T, Self>
    where
        F: FnOnce() -> T + UnwindSafe,
    {
        match panic::catch_unwind(f) {
            Ok(t) => Ok(t),
            Err(payload) => match payload.downcast::<salsa::Cancelled>() {
                Ok(cancelled) => Err(Self::Salsa(*cancelled)),
                Err(payload) => match payload.downcast::<TypecheckCancelled>() {
                    Ok(cancelled) => Err(Self::Typecheck(*cancelled)),
                    Err(payload) => panic::resume_unwind(payload),
                },
            },
        }
    }
}

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Salsa(err) => err.fmt(f),
            Self::Typecheck(err) => err.fmt(f),
        }
    }
}

#[derive(Debug)]
pub struct TypecheckCancelled;

impl TypecheckCancelled {
    pub(crate) fn throw(self) -> ! {
        panic::resume_unwind(Box::new(self))
    }
}

impl std::fmt::Display for TypecheckCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("type inference cancelled")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Clone, Debug)]
pub struct InferenceOptions {
    pub infer_ctx_attributes: bool,
    pub use_code_flow_analysis: bool,
    pub allow_unused_definitions: bool,
    pub preview_diagnostics: bool,
}

impl Default for InferenceOptions {
    fn default() -> Self {
        Self {
            infer_ctx_attributes: true,
            use_code_flow_analysis: true,
            allow_unused_definitions: false,
            preview_diagnostics: false,
        }
    }
}

#[derive(Default)]
pub(super) struct SharedState {
    pub(super) options: InferenceOptions,
    cancellations: AtomicCell<usize>,
    primary: Mutex<InferenceMemo>,
    // CLI checks and noninteractive clients pay for just one memo.
    interactive: OnceLock<Mutex<InferenceMemo>>,
    dependencies: Mutex<invalidation::Dependencies>,
    // Serialize migration with a concurrent explicit cache reset.
    transition: Mutex<()>,
    validation: Option<invalidation::Validation>,
    shapes: Mutex<FxHashMap<Function, Vec<Weak<SpecializedFuncKey>>>>,
    metrics: Arc<metrics::Counters>,
}

impl SharedState {
    /// Both writers must agree about which call shapes fit the revision's
    /// budget, including when a hover reaches a late call before a file check.
    /// Only the key is shared. A memo or an in-flight call owns the strong
    /// reference, so an unwound transaction releases its unused reservations.
    pub(super) fn reserve_shape(
        &self,
        key: SpecializedFuncKey,
        body_bytes: usize,
        memo: &mut InferenceMemo,
    ) -> Option<Arc<SpecializedFuncKey>> {
        const MAX_SPECIALIZATIONS: usize = 16;
        const MAX_SPECIALIZED_BYTES: usize = 128 * 1024;
        // Hold this lock only for admission, never across recursive inference.
        let mut shapes = self.shapes.lock();
        let entries = shapes.entry(key.0).or_default();
        let live: SmallVec<[_; MAX_SPECIALIZATIONS]> =
            entries.iter().filter_map(Weak::upgrade).collect();
        if let Some(existing) = live.iter().find(|entry| entry.as_ref() == &key) {
            return Some(Arc::clone(existing));
        }
        if live.len() >= MAX_SPECIALIZATIONS
            || body_bytes.saturating_mul(live.len() + 1) > MAX_SPECIALIZED_BYTES
        {
            // A cached fallback depends on these keys even if the other
            // writer later unwinds. Retain them only as long as this memo.
            memo.fallback_shapes
                .entry(key.0)
                .or_insert_with(|| live.into_vec());
            return None;
        }
        entries.retain(|entry| entry.strong_count() > 0);
        let admitted = Arc::new(key);
        entries.push(Arc::downgrade(&admitted));
        Some(admitted)
    }

    pub(super) fn check_cancelled(&self) {
        if self.cancellations.load() != 0 {
            TypecheckCancelled.throw();
        }
    }
}

#[derive(Clone, Default)]
pub struct GlobalContext {
    shared_state: Arc<SharedState>,
    interactive: bool,
    request_cancelled: Option<Arc<AtomicBool>>,
}

impl GlobalContext {
    pub fn new(options: InferenceOptions) -> Self {
        Self::with_metrics(options, Arc::default())
    }

    fn with_metrics(options: InferenceOptions, metrics: Arc<metrics::Counters>) -> Self {
        Self {
            shared_state: Arc::new(SharedState {
                options,
                metrics,
                ..Default::default()
            }),
            interactive: false,
            request_cancelled: None,
        }
    }

    /// All interactive snapshots in this revision share the same writer.
    /// No worker can create a private cache or acquire both writers.
    #[must_use]
    pub fn interactive(&self) -> Self {
        Self {
            shared_state: Arc::clone(&self.shared_state),
            interactive: true,
            request_cancelled: self.request_cancelled.clone(),
        }
    }

    /// Attach the lifetime of one request to a snapshot. Cancelling it must
    /// leave unrelated requests and their committed inference results intact.
    #[must_use]
    pub fn with_cancellation(mut self, flag: Arc<AtomicBool>) -> Self {
        self.request_cancelled = Some(flag);
        self
    }

    fn check_request(&self) {
        self.shared_state.check_cancelled();
        if self
            .request_cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            TypecheckCancelled.throw();
        }
    }

    /// Old snapshots may still run after cancellation. Their results must
    /// never be visible to a reader of the new inputs.
    #[must_use]
    pub fn next_revision(&self) -> Self {
        Self::with_metrics(
            self.shared_state.options.clone(),
            Arc::clone(&self.shared_state.metrics),
        )
    }

    pub fn inference_stats(&self) -> String {
        self.shared_state.metrics.summary()
    }

    pub(super) fn options(&self) -> &InferenceOptions {
        &self.shared_state.options
    }

    pub fn cancel(&self) -> CancelGuard<'_> {
        self.shared_state.cancellations.fetch_add(1);
        CancelGuard { gcx: self }
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
        // A waiter owns a Salsa snapshot. Release it promptly on an edit,
        // even if the current owner is blocked inside an external file load.
        mutex.try_lock().unwrap_or_else(|| {
            loop {
                if let Some(lock) = mutex.try_lock_for(Duration::from_millis(2)) {
                    break lock;
                }
                self.check_request();
            }
        })
    }

    pub fn with_tcx<F, T>(&self, db: &dyn Db, mut f: F) -> T
    where
        F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
    {
        let shared = &self.shared_state;
        self.check_request();
        if let Some(validation) = &shared.validation {
            validation.ensure_ready(self, db);
        }
        let memo = if self.interactive {
            shared.interactive.get_or_init(Mutex::default)
        } else {
            &shared.primary
        };
        let started = std::time::Instant::now();
        let mut committed = self.lock(memo);
        let wait = started.elapsed();
        self.check_request();
        // Each writer temporarily owns its memo. Taking ownership avoids cloning
        // the tables. On unwind, leave an empty memo for a safe cold retry.
        let mut cx = InferenceContext {
            memo: std::mem::take(&mut *committed),
            ..Default::default()
        };
        let _guard = InTcxGuard(IN_TCX.replace(true));
        let mut tcx = TyContext {
            db,
            cx: &mut cx,
            intrinsics: intrinsic_types(db),
            shared_state: Arc::clone(&self.shared_state),
        };
        tcx.unwind_if_cancelled();
        let result = f(&mut tcx);
        tcx.unwind_if_cancelled();
        cx.flush_diagnostics();
        shared
            .metrics
            .record_query(wait, cx.stats, self.interactive);
        *committed = cx.memo;
        // A cancelled reader can finish a transaction, but must stop before
        // its next lookup. Preserve warm data for other requests.
        drop(committed);
        self.check_request();
        result
    }

    pub fn try_with_tcx<F, T>(&self, db: &dyn Db, f: F) -> Option<T>
    where
        F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
    {
        if IN_TCX.get() {
            return None;
        }
        Some(self.with_tcx(db, f))
    }
}

thread_local! {
    static IN_TCX: Cell<bool> = const { Cell::new(false) };
}

/// Displaying a type can request more inference. Do not re-enter a query
/// through formatting, and restore the previous flag even during an unwind.
struct InTcxGuard(bool);

impl Drop for InTcxGuard {
    fn drop(&mut self) {
        IN_TCX.set(self.0);
    }
}

pub(crate) fn with_tcx<F, T>(db: &dyn Db, f: F) -> T
where
    F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
{
    db.gcx().with_tcx(db, f)
}

pub(crate) fn try_with_tcx<F, T>(db: &dyn Db, f: F) -> Option<T>
where
    F: FnMut(&mut TyContext<'_>) -> T + UnwindSafe,
{
    db.gcx().try_with_tcx(db, f)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CodeFlowCacheKey {
    pub(super) file: File,
    pub(super) execution_scope: ExecutionScopeId,
    pub(super) name: Name,
    pub(super) flow_node: FlowNodeId,
}

pub(crate) type SpecializedFuncKey = (Function, SmallVec<[(usize, Ty); 4]>);

/// A file can accumulate diagnostics through hover before its first full check.
/// Only a completed check publishes an export summary, including for empty files.
#[derive(Default)]
pub(super) struct FileInference {
    pub(super) diagnostics: Arc<[Diagnostic]>,
    pub(super) exports: Option<Arc<FxHashMap<Name, Ty>>>,
    pub(super) type_of_expr: FxHashMap<ExprId, Ty>,
    pub(super) source_assign_done: FxHashSet<ExprId>,
    pub(super) type_of_param: FxHashMap<ParamId, Ty>,
    pub(super) param_evidence: FxHashMap<ParamId, crate::ParamEvidence>,
    pub(super) func_ret_ty: FxHashMap<StmtId, Ty>,
    pub(super) flow_node_type_cache: FxHashMap<CodeFlowCacheKey, Option<Ty>>,
    pub(super) definition_is_used: FxHashMap<Either<ExprId, StmtId>, bool>,
    pub(super) termination: FxHashMap<termination::Key, bool>,
}

/// Completed results, valid only for this revision and its fixed options.
#[derive(Default)]
pub(super) struct InferenceMemo {
    pub(super) files: FxHashMap<File, FileInference>,
    pub(super) resolved_load_stmts: FxHashMap<FileLoadStmt, Option<File>>,
    pub(super) type_of_load_item: FxHashMap<FileLoadItemId, Ty>,
    pub(super) specialized_func_ret_ty: FxHashMap<Arc<SpecializedFuncKey>, Ty>,
    pub(super) fallback_shapes: FxHashMap<Function, Vec<Arc<SpecializedFuncKey>>>,
}

impl InferenceMemo {
    pub(super) fn file(&self, file: File) -> &FileInference {
        static EMPTY: std::sync::LazyLock<FileInference> =
            std::sync::LazyLock::new(FileInference::default);
        match self.files.get(&file) {
            Some(results) => results,
            None => &EMPTY,
        }
    }

    pub(super) fn file_mut(&mut self, file: File) -> &mut FileInference {
        self.files.entry(file).or_default()
    }
}

/// The query owns the revision memo until it returns successfully. Cycle
/// sentinels, flow approximations and speculative bindings never outlive it.
#[derive(Default)]
pub(crate) struct InferenceContext {
    pub(super) memo: InferenceMemo,
    pub(super) pending: FxHashMap<File, Vec<Diagnostic>>,
    pub(super) active_termination: FxHashSet<termination::Key>,
    pub(super) stats: metrics::QueryStats,
    pub(super) specialized_params: SmallVec<[FileParamId; 4]>,
    pub(super) load_resolution_stack: Vec<(File, LoadStmt)>,
    pub(super) active_params: FxHashSet<FileParamId>,
    pub(super) active_func_ret_ty: FxHashSet<InFile<StmtId>>,
    pub(super) active_lambda_ret_ty: FxHashSet<InFile<ExprId>>,
    pub(super) specialization_depth: usize,
    pub(super) source_assign_in_progress: FxHashSet<FileExprId>,
    pub(super) active_container_refinements: FxHashSet<FileExprId>,
    pub(super) flow_node_in_progress: FxHashMap<CodeFlowCacheKey, Ty>,
}

impl InferenceContext {
    pub(super) fn flush_diagnostics(&mut self) {
        for (file, pending) in self.pending.drain() {
            let result = self.memo.files.entry(file).or_default();
            if result.diagnostics.is_empty() {
                result.diagnostics = pending.into();
            } else {
                let mut all = result.diagnostics.to_vec();
                all.extend(pending);
                result.diagnostics = all.into();
            }
        }
    }
}

pub struct CancelGuard<'a> {
    gcx: &'a GlobalContext,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        // Keep cancellation asserted while draining both writers, but never
        // hold two locks together. Overlapping guards must all finish before
        // new work can enter this revision.
        let shared = &self.gcx.shared_state;
        let _transition = shared.transition.lock();
        shared.clear_memos();
        shared.cancellations.fetch_sub(1);
    }
}

pub struct TyContext<'a> {
    pub(super) db: &'a dyn Db,
    pub(super) cx: &'a mut InferenceContext,
    pub(super) intrinsics: Intrinsics,
    pub(super) shared_state: Arc<SharedState>,
}
