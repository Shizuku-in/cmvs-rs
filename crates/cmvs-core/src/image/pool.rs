//! Persistent, zero-dependency worker pool for parallel image-plane and strip decoding.
//!
//! Avoids per-decode `pthread_create`/`join` overhead while exposing a closure-scoped
//! API so workers can borrow `&'env` inputs and disjoint `&'env mut` output bands without
//! copying whole files or frames. On `wasm32`, work executes synchronously on the calling thread.
use super::DecodeThreads;
use std::marker::PhantomData;

type ScopeMarker<'scope, 'env> = PhantomData<(fn(&'scope ()) -> &'scope (), &'env ())>;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::{DecodeThreads, ScopeMarker};
    use std::{
        collections::VecDeque,
        marker::PhantomData,
        sync::{Arc, Condvar, Mutex, OnceLock},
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
                if result.is_err() {
                    break;
                }
                spawned += 1;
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

    struct ScopeShared {
        pending: Mutex<VecDeque<Job>>,
        /// `(submitted, finished)`; incremented before push and in a drop guard after run.
        state: Mutex<(usize, usize)>,
        done_cv: Condvar,
        panic_slot: Mutex<Option<Box<dyn std::any::Any + Send>>>,
    }

    impl ScopeShared {
        fn run_one(&self) -> bool {
            let job = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some(job) = job else {
                return false;
            };
            struct Finish<'a>(&'a ScopeShared);
            impl Drop for Finish<'_> {
                fn drop(&mut self) {
                    let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.1 += 1;
                    if st.1 == st.0 {
                        self.0.done_cv.notify_one();
                    }
                }
            }
            let _finish = Finish(self);
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
                let mut slot = self.panic_slot.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(payload);
                }
            }
            true
        }
    }

    /// Scoped work submitter backed by the persistent worker pool.
    ///
    /// Every spawned job (including child jobs spawned via the worker's `&Scope`) is
    /// guaranteed to finish before [`scope`] returns or unwinds.
    pub(crate) struct Scope<'scope, 'env: 'scope> {
        pool: Option<Arc<Pool>>,
        shared: Option<Arc<ScopeShared>>,
        _marker: ScopeMarker<'scope, 'env>,
    }

    impl<'scope, 'env: 'scope> Scope<'scope, 'env> {
        pub(crate) fn spawn<F>(&self, job: F)
        where
            F: FnOnce(&Scope<'scope, 'env>) + Send + 'scope,
        {
            let Some((pool, shared)) = self.pool.as_ref().zip(self.shared.as_ref()) else {
                job(self);
                return;
            };
            let worker_scope = Scope {
                pool: Some(Arc::clone(pool)),
                shared: Some(Arc::clone(shared)),
                _marker: PhantomData,
            };
            let boxed: Box<dyn FnOnce() + Send + 'scope> = Box::new(move || job(&worker_scope));
            // SAFETY: `scope()` blocks in `WaitGuard::drop` until every spawned job—and any
            // child job it transitively spawns before returning—has finished, both on normal
            // return and on unwind, so all `'scope` borrows remain valid for the job's lifetime.
            #[allow(unsafe_code)]
            let erased: Job = unsafe {
                std::mem::transmute::<
                    Box<dyn FnOnce() + Send + 'scope>,
                    Box<dyn FnOnce() + Send + 'static>,
                >(boxed)
            };
            {
                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.0 += 1;
            }
            shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(erased);
            let worker_shared = Arc::clone(shared);
            {
                let mut state = pool.queue.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .jobs
                    .push_back(Box::new(move || while worker_shared.run_one() {}));
                pool.queue.ready.notify_one();
            }
        }
    }

    struct WaitGuard {
        shared: Arc<ScopeShared>,
        active: bool,
    }

    impl Drop for WaitGuard {
        fn drop(&mut self) {
            if !self.active {
                return;
            }
            // Unwinding path: cancel unstarted work, drop cancelled closures outside locks,
            // then wait for any already-running workers to finish before returning/unwinding.
            let cancelled_jobs: Vec<Job> = {
                let mut pending = self
                    .shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                pending.drain(..).collect()
            };
            let cancelled = cancelled_jobs.len();
            drop(cancelled_jobs);
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.1 += cancelled;
            while st.1 < st.0 {
                st = self
                    .shared
                    .done_cv
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    pub(super) fn scope<'env, F, R>(threads: DecodeThreads, f: F) -> R
    where
        F: for<'scope> FnOnce(&Scope<'scope, 'env>) -> R,
    {
        let pool = if threads.extra > 0 {
            let p = get_pool(threads.extra, threads.on_start);
            (p.workers > 0).then_some(p)
        } else {
            None
        };
        let Some(pool) = pool else {
            let inline = Scope {
                pool: None,
                shared: None,
                _marker: PhantomData,
            };
            return f(&inline);
        };
        let shared = Arc::new(ScopeShared {
            pending: Mutex::new(VecDeque::new()),
            state: Mutex::new((0, 0)),
            done_cv: Condvar::new(),
            panic_slot: Mutex::new(None),
        });
        let mut guard = WaitGuard {
            shared: Arc::clone(&shared),
            active: true,
        };
        let scope = Scope {
            pool: Some(pool),
            shared: Some(Arc::clone(&shared)),
            _marker: PhantomData,
        };
        let result = f(&scope);
        // Calling thread drains remaining tasks concurrently with pool workers.
        while shared.run_one() {}
        {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.1 < st.0 {
                st = shared.done_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
        guard.active = false;
        if let Some(payload) = shared
            .panic_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            std::panic::resume_unwind(payload);
        }
        result
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::Scope;

#[cfg(target_arch = "wasm32")]
pub(crate) struct Scope<'scope, 'env: 'scope> {
    _marker: ScopeMarker<'scope, 'env>,
}

#[cfg(target_arch = "wasm32")]
impl<'scope, 'env: 'scope> Scope<'scope, 'env> {
    pub(crate) fn spawn<F>(&self, job: F)
    where
        F: FnOnce(&Scope<'scope, 'env>) + Send + 'scope,
    {
        job(self);
    }
}

pub(super) fn scope<'env, F, R>(threads: DecodeThreads, f: F) -> R
where
    F: for<'scope> FnOnce(&Scope<'scope, 'env>) -> R,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        native::scope(threads, f)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = threads;
        let inline = Scope {
            _marker: PhantomData,
        };
        f(&inline)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{DecodeThreads, native::Pool, scope};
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

    #[test]
    fn scoped_pool_handles_nested_spawns_and_disjoint_borrows() {
        let mut out = vec![0usize; 64];
        let threads = DecodeThreads {
            extra: 3,
            on_start: None,
        };
        scope(threads, |s| {
            let (left, right) = out.split_at_mut(32);
            s.spawn(move |inner| {
                for (i, chunk) in left.chunks_mut(8).enumerate() {
                    inner.spawn(move |_| {
                        for (j, slot) in chunk.iter_mut().enumerate() {
                            *slot = i * 8 + j + 1;
                        }
                    });
                }
            });
            for (i, chunk) in right.chunks_mut(8).enumerate() {
                s.spawn(move |_| {
                    for (j, slot) in chunk.iter_mut().enumerate() {
                        *slot = 32 + i * 8 + j + 1;
                    }
                });
            }
        });
        assert_eq!(out, (1..=64).collect::<Vec<_>>());
    }

    #[test]
    fn scoped_pool_waits_for_in_flight_work_on_caller_panic() {
        let threads = DecodeThreads {
            extra: 2,
            on_start: None,
        };
        let mut data = vec![0u8; 4096];
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scope(threads, |s| {
                let slice = &mut data[..];
                s.spawn(move |_| {
                    std::thread::sleep(Duration::from_millis(10));
                    slice.fill(0x5a);
                });
                panic!("caller failure");
            });
        }));
        assert!(result.is_err());
        // Either the job finished before drop or was cancelled before starting; never torn.
        assert!(data.iter().all(|&b| b == 0x5a) || data.iter().all(|&b| b == 0));
    }
}
