//! Persistent, zero-dependency worker pool for parallel image-plane and strip decoding.
//!
//! Avoids per-decode `pthread_create`/`join` overhead without using `unsafe` code.
//! On `wasm32`, work executes synchronously on the calling thread.
use super::DecodeThreads;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::DecodeThreads;
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Condvar, Mutex, OnceLock,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    type Job = Box<dyn FnOnce() + Send>;

    struct QueueState {
        jobs: VecDeque<Job>,
        closed: bool,
    }

    pub(super) struct Queue {
        state: Mutex<QueueState>,
        ready: Condvar,
    }

    pub(super) struct Pool {
        pub(super) queue: Arc<Queue>,
        pub(super) workers: usize,
    }

    impl Drop for Pool {
        fn drop(&mut self) {
            let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            self.queue.ready.notify_all();
        }
    }

    impl Pool {
        pub(super) fn new(extra: usize, on_start: Option<fn(usize)>) -> Self {
            let queue = Arc::new(Queue {
                state: Mutex::new(QueueState {
                    jobs: VecDeque::new(),
                    closed: false,
                }),
                ready: Condvar::new(),
            });
            let mut spawned = 0usize;
            for index in 0..extra {
                let q = Arc::clone(&queue);
                let result = thread::Builder::new()
                    .name("image decode".into())
                    .stack_size(256 << 10)
                    .spawn(move || {
                        if let Some(hook) = on_start {
                            hook(index);
                        }
                        loop {
                            let job = {
                                let mut state = q.state.lock().unwrap_or_else(|e| e.into_inner());
                                while state.jobs.is_empty() && !state.closed {
                                    state = q.ready.wait(state).unwrap_or_else(|e| e.into_inner());
                                }
                                match state.jobs.pop_front() {
                                    Some(job) => job,
                                    None => return,
                                }
                            };
                            job();
                        }
                    });
                if result.is_ok() {
                    spawned += 1;
                }
            }
            Self {
                queue,
                workers: spawned,
            }
        }
    }

    type PoolKey = (usize, usize);
    type PoolRegistry = Mutex<Vec<(PoolKey, Arc<Pool>)>>;
    static POOLS: OnceLock<PoolRegistry> = OnceLock::new();

    fn get_pool(extra: usize, on_start: Option<fn(usize)>) -> Arc<Pool> {
        let key = (extra, on_start.map_or(0, |f| f as usize));
        let registry = POOLS.get_or_init(|| Mutex::new(Vec::new()));
        let mut pools = registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, pool)) = pools.iter().find(|(k, _)| *k == key) {
            return Arc::clone(pool);
        }
        let pool = Arc::new(Pool::new(extra, on_start));
        if pools.len() < 8 {
            pools.push((key, Arc::clone(&pool)));
        }
        pool
    }

    pub(super) fn map_owned<T, R, F>(threads: DecodeThreads, tasks: Vec<T>, run: F) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static,
    {
        let count = tasks.len();
        let extra = threads.extra.min(count.saturating_sub(1));
        if extra == 0 {
            return tasks.into_iter().map(run).collect();
        }
        let pool = get_pool(threads.extra, threads.on_start);
        let workers = extra.min(pool.workers);
        if workers == 0 {
            return tasks.into_iter().map(run).collect();
        }

        let run = Arc::new(run);
        let pending = Arc::new(Mutex::new(
            tasks
                .into_iter()
                .enumerate()
                .collect::<VecDeque<(usize, T)>>(),
        ));
        let results: Arc<Mutex<Vec<(usize, R)>>> = Arc::new(Mutex::new(Vec::with_capacity(count)));
        let done_count = Arc::new(AtomicUsize::new(0));
        let done_notify = Arc::new((Mutex::new(false), Condvar::new()));
        let panic_slot: Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>> =
            Arc::new(Mutex::new(None));

        let finish_one =
            |done_count: &AtomicUsize, done_notify: &(Mutex<bool>, Condvar), count: usize| {
                if done_count.fetch_add(1, Ordering::AcqRel) + 1 == count {
                    let mut done = done_notify.0.lock().unwrap_or_else(|e| e.into_inner());
                    *done = true;
                    done_notify.1.notify_one();
                }
            };

        // Enqueue `workers` helper turns into the persistent pool.
        {
            let mut state = pool.queue.state.lock().unwrap_or_else(|e| e.into_inner());
            for _ in 0..workers {
                let run = Arc::clone(&run);
                let pending = Arc::clone(&pending);
                let results = Arc::clone(&results);
                let done_count = Arc::clone(&done_count);
                let done_notify = Arc::clone(&done_notify);
                let panic_slot = Arc::clone(&panic_slot);
                state.jobs.push_back(Box::new(move || {
                    loop {
                        let next = pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pop_front();
                        let Some((index, task)) = next else {
                            return;
                        };
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(task))) {
                            Ok(value) => {
                                results
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push((index, value));
                            }
                            Err(payload) => {
                                let mut slot = panic_slot.lock().unwrap_or_else(|e| e.into_inner());
                                if slot.is_none() {
                                    *slot = Some(payload);
                                }
                            }
                        }
                        finish_one(&done_count, &done_notify, count);
                    }
                }));
            }
            if workers == 1 {
                pool.queue.ready.notify_one();
            } else {
                pool.queue.ready.notify_all();
            }
        }

        // Calling thread drains remaining tasks concurrently with workers.
        loop {
            let next = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some((index, task)) = next else {
                break;
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(task))) {
                Ok(value) => {
                    results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((index, value));
                }
                Err(payload) => {
                    let mut slot = panic_slot.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        *slot = Some(payload);
                    }
                }
            }
            finish_one(&done_count, &done_notify, count);
        }

        // Wait for any in-flight worker tasks of this batch to complete.
        if done_count.load(Ordering::Acquire) < count {
            let mut done = done_notify.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                done = done_notify.1.wait(done).unwrap_or_else(|e| e.into_inner());
            }
        }

        if let Some(payload) = panic_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            std::panic::resume_unwind(payload);
        }

        let mut collected = std::mem::take(&mut *results.lock().unwrap_or_else(|e| e.into_inner()));
        collected.sort_by_key(|(index, _)| *index);
        collected.into_iter().map(|(_, value)| value).collect()
    }

    type BatchQueue<R> = Mutex<VecDeque<(usize, Box<dyn FnOnce() -> R + Send>)>>;

    struct BatchShared<R> {
        pending: BatchQueue<R>,
        results: Mutex<Vec<(usize, R)>>,
        /// `(completed, final_total)`; `final_total` starts as `usize::MAX` until `finish()`.
        done: Mutex<(usize, usize)>,
        done_cv: Condvar,
        panic_slot: Mutex<Option<Box<dyn std::any::Any + Send>>>,
    }

    impl<R> BatchShared<R> {
        fn run_one(&self) -> bool {
            let next = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some((index, job)) = next else {
                return false;
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
                Ok(value) => {
                    self.results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((index, value));
                }
                Err(payload) => {
                    let mut slot = self.panic_slot.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        *slot = Some(payload);
                    }
                }
            }
            let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
            done.0 += 1;
            if done.0 == done.1 {
                self.done_cv.notify_one();
            }
            true
        }
    }

    pub(crate) struct StreamingBatch<R: Send + 'static> {
        pool: Option<Arc<Pool>>,
        shared: Option<Arc<BatchShared<R>>>,
        inline: Vec<R>,
        submitted: usize,
    }

    impl<R: Send + 'static> StreamingBatch<R> {
        pub(super) fn new(threads: DecodeThreads) -> Self {
            let pool = if threads.extra > 0 {
                let p = get_pool(threads.extra, threads.on_start);
                (p.workers > 0).then_some(p)
            } else {
                None
            };
            let shared = pool.as_ref().map(|_| {
                Arc::new(BatchShared {
                    pending: Mutex::new(VecDeque::new()),
                    results: Mutex::new(Vec::new()),
                    done: Mutex::new((0, usize::MAX)),
                    done_cv: Condvar::new(),
                    panic_slot: Mutex::new(None),
                })
            });
            Self {
                pool,
                shared,
                inline: Vec::new(),
                submitted: 0,
            }
        }

        pub(crate) fn submit(&mut self, job: impl FnOnce() -> R + Send + 'static) {
            let Some((pool, shared)) = self.pool.as_ref().zip(self.shared.as_ref()) else {
                self.inline.push(job());
                return;
            };
            let index = self.submitted;
            self.submitted += 1;
            shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back((index, Box::new(job)));
            let worker_shared = Arc::clone(shared);
            {
                let mut state = pool.queue.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .jobs
                    .push_back(Box::new(move || while worker_shared.run_one() {}));
                pool.queue.ready.notify_one();
            }
        }

        pub(crate) fn finish(mut self) -> Vec<R> {
            let Some(shared) = self.shared.take() else {
                return std::mem::take(&mut self.inline);
            };
            let total = self.submitted;
            // Calling thread helps drain any unstarted tasks so concurrent callers never deadlock.
            while shared.run_one() {}
            {
                let mut done = shared.done.lock().unwrap_or_else(|e| e.into_inner());
                done.1 = total;
                while done.0 < total {
                    done = shared.done_cv.wait(done).unwrap_or_else(|e| e.into_inner());
                }
            }
            if let Some(payload) = shared
                .panic_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                std::panic::resume_unwind(payload);
            }
            let mut collected =
                std::mem::take(&mut *shared.results.lock().unwrap_or_else(|e| e.into_inner()));
            collected.sort_by_key(|(index, _)| *index);
            collected.into_iter().map(|(_, value)| value).collect()
        }
    }

    impl<R: Send + 'static> Drop for StreamingBatch<R> {
        fn drop(&mut self) {
            if let Some(shared) = self.shared.take() {
                // Early exit (e.g. decode error): drop unstarted work immediately.
                shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::StreamingBatch;

#[cfg(target_arch = "wasm32")]
pub(crate) struct StreamingBatch<R> {
    inline: Vec<R>,
}

#[cfg(target_arch = "wasm32")]
impl<R: Send + 'static> StreamingBatch<R> {
    fn new(_threads: DecodeThreads) -> Self {
        Self { inline: Vec::new() }
    }
    pub(crate) fn submit(&mut self, job: impl FnOnce() -> R + Send + 'static) {
        self.inline.push(job());
    }
    pub(crate) fn finish(self) -> Vec<R> {
        self.inline
    }
}

pub(super) fn streaming_batch<R: Send + 'static>(threads: DecodeThreads) -> StreamingBatch<R> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        native::StreamingBatch::new(threads)
    }
    #[cfg(target_arch = "wasm32")]
    {
        StreamingBatch::new(threads)
    }
}

pub(super) fn map_owned<T, R, F>(threads: DecodeThreads, tasks: Vec<T>, run: F) -> Vec<R>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> R + Send + Sync + 'static,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        native::map_owned(threads, tasks, run)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = threads;
        tasks.into_iter().map(run).collect()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::native::Pool;
    use std::{sync::Arc, time::Duration};

    #[test]
    fn dropping_pool_wakes_and_terminates_workers() {
        let pool = Pool::new(2, None);
        assert_eq!(pool.workers, 2);
        let queue = Arc::clone(&pool.queue);
        assert_eq!(Arc::strong_count(&queue), 4); // pool + test + 2 workers
        drop(pool);
        for _ in 0..100 {
            if Arc::strong_count(&queue) == 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            Arc::strong_count(&queue),
            1,
            "worker threads failed to exit after Pool::drop"
        );
    }
}
