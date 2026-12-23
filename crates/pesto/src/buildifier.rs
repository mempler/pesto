use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crossbeam_channel::Sender;
use crossbeam_channel::bounded;
use parking_lot::RwLock;
use pesto_bazel::APIContext;
use pesto_bazel::process;
use pesto_common::FileId;

use crate::diagnostics::Diagnostics;
use crate::dispatcher::RequestWork;
use crate::document::DocumentManager;
use crate::event_loop::Task;
use crate::handlers::requests;
use crate::server::Server;

const DEADLINE: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const FORMAT_QUEUE_CAPACITY: usize = 4;

/// Immutable input for a blocking tool. Never hold a Salsa snapshot or a
/// document lock while waiting for an external process.
pub(crate) struct BuildifierInput {
    submitted: Instant,
    executable: String,
    path: PathBuf,
    file_type: &'static str,
    pub(crate) contents: String,
}

impl BuildifierInput {
    pub(crate) fn new(server: &Server, file: FileId) -> Option<Self> {
        let documents = server.document_manager.read();
        let doc = documents.get(file)?;
        let file_type = match doc.info.api_context {
            APIContext::Build => "build",
            APIContext::Bzl | APIContext::Scl | APIContext::Prelude => "bzl",
            APIContext::Module => "module",
            APIContext::Workspace => "workspace",
            APIContext::Bazelrc | APIContext::Bazeliskrc => return None,
            _ => "default",
        };
        // Bound queued text as well as output. Do not send truncated input.
        if doc.contents.len() > MAX_BYTES {
            return None;
        }
        Some(Self {
            submitted: Instant::now(),
            executable: server
                .config
                .args
                .buildifier_path
                .clone()
                .unwrap_or_else(|| "buildifier".into()),
            path: documents.lookup_by_file_id(file),
            file_type,
            contents: doc.contents.clone(),
        })
    }

    pub(crate) fn run(&self, args: &[&str], cancelled: impl Fn() -> bool) -> io::Result<Output> {
        process::run(
            Command::new(&self.executable)
                .args(args)
                .args(["-type", self.file_type, "-path"])
                .arg(&self.path),
            Some(self.contents.as_bytes()),
            DEADLINE.saturating_sub(self.submitted.elapsed()),
            MAX_BYTES,
            cancelled,
        )
    }
}

/// Keep formatting responsive when background lint is slow. Each channel
/// admits exactly one active tool. No queued task holds an analysis snapshot.
pub(crate) struct BuildifierSupervisor {
    formatter: Worker<(RequestWork, Option<BuildifierInput>)>,
    linter: Worker<(Diagnostics, BuildifierInput)>,
    generation: Arc<AtomicU64>,
}

impl BuildifierSupervisor {
    pub(crate) fn new(
        tasks: Sender<Task>,
        documents: Arc<RwLock<DocumentManager>>,
    ) -> io::Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let format_generation = Arc::clone(&generation);
        // The unwind boundary only reads a stamp, never mutates editor state.
        let documents = std::panic::AssertUnwindSafe(documents);
        let lint_generation = Arc::clone(&generation);
        let formatter = Worker::new(
            "pesto-format",
            FORMAT_QUEUE_CAPACITY,
            tasks.clone(),
            move |(work, input): (RequestWork, _), stop| {
                let cancelled = Arc::clone(&work.cancelled);
                let submitted = work.generation;
                let origin = work.origin;
                let documents = &documents;
                work.run(|| {
                    requests::formatting(input, || {
                        stop.load(Ordering::Relaxed)
                            || cancelled.load(Ordering::Relaxed)
                            || (format_generation.load(Ordering::Relaxed) > submitted
                                && origin.is_some_and(|stamp| {
                                    documents.read().stamp(stamp.file_id) != Some(stamp)
                                }))
                    })
                })
            },
        )?;
        let linter = Worker::new(
            "pesto-lint",
            16,
            tasks,
            move |(messages, input): (Diagnostics, _), stop| {
                let submitted = messages.generation;
                Task::LintReady(messages.lint(input, || {
                    stop.load(Ordering::Relaxed)
                        || lint_generation.load(Ordering::Relaxed) > submitted
                }))
            },
        )?;
        Ok(Self {
            formatter,
            linter,
            generation,
        })
    }

    pub(crate) fn invalidate(&self, generation: u64) {
        self.generation.store(generation, Ordering::Relaxed);
    }

    pub(crate) fn format(
        &self,
        work: RequestWork,
        input: Option<BuildifierInput>,
    ) -> Result<(), Box<RequestWork>> {
        self.formatter
            .submit((work, input))
            .map_err(|(work, _)| Box::new(work))
    }

    pub(crate) fn lint(
        &self,
        messages: Diagnostics,
        input: BuildifierInput,
    ) -> Result<(), Diagnostics> {
        self.linter
            .submit((messages, input))
            .map_err(|(messages, _)| messages)
    }
}

struct Worker<Job> {
    jobs: Option<Sender<Job>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl<Job: Send + 'static> Worker<Job> {
    fn new(
        name: &str,
        capacity: usize,
        tasks: Sender<Task>,
        run: impl Fn(Job, &AtomicBool) -> Task + Send + 'static,
    ) -> io::Result<Self> {
        let (jobs, receiver) = bounded(capacity);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let handle = thread::Builder::new().name(name.into()).spawn(move || {
            while let Ok(job) = receiver.recv() {
                if stopping.load(Ordering::Relaxed) || tasks.send(run(job, &stopping)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            jobs: Some(jobs),
            stop,
            handle: Some(handle),
        })
    }

    fn submit(&self, job: Job) -> Result<(), Job> {
        self.jobs
            .as_ref()
            .unwrap()
            .try_send(job)
            .map_err(crossbeam_channel::TrySendError::into_inner)
    }
}

impl<Job> Drop for Worker<Job> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.jobs.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
