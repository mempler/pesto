use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use rayon::ThreadPool;
use rayon::ThreadPoolBuilder;

pub(crate) struct TaskPool<T> {
    sender: Sender<T>,
    inner: ThreadPool,
}

impl<T> TaskPool<T> {
    pub(crate) fn new(
        sender: Sender<T>,
        name: &'static str,
        num_threads: usize,
    ) -> anyhow::Result<Self> {
        let thread_pool = ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .thread_name(move |i| format!("pesto-{name}-{i}"))
            .build()?;
        Ok(Self {
            sender,
            inner: thread_pool,
        })
    }

    pub(crate) fn spawn<F>(&self, f: F)
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.inner.spawn({
            let sender = self.sender.clone();
            move || {
                // A request can finish after the client shut down.
                let _ = sender.send(f());
            }
        });
    }

    pub(crate) fn spawn_with_sender<F>(&self, f: F)
    where
        T: Send + 'static,
        F: FnOnce(Sender<T>) + Send + 'static,
    {
        self.inner.spawn({
            let sender = self.sender.clone();
            move || f(sender)
        });
    }
}

pub(crate) struct TaskPoolHandle<T> {
    pub(crate) receiver: Receiver<T>,
    pool: TaskPool<T>,
}

impl<T> TaskPoolHandle<T> {
    pub(crate) fn new(receiver: Receiver<T>, pool: TaskPool<T>) -> Self {
        Self { receiver, pool }
    }

    pub(crate) fn spawn<F>(&self, f: F)
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.pool.spawn(f);
    }

    /// Keep all workers parked until the test drops the sender. These jobs
    /// bypass admission and must not emit spurious completion events.
    #[cfg(test)]
    pub(crate) fn park_workers(&self) -> (usize, Sender<()>) {
        let workers = self.pool.inner.current_num_threads();
        let (began, started) = crossbeam_channel::bounded(workers);
        let (release, blocked) = crossbeam_channel::bounded(0);
        for _ in 0..workers {
            let began = began.clone();
            let blocked = blocked.clone();
            self.pool.inner.spawn(move || {
                let _ = began.send(());
                let _ = blocked.recv();
            });
        }
        for _ in 0..workers {
            started
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        (workers, release)
    }
}
