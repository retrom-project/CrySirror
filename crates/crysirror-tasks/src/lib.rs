// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. A copy is available at https://mozilla.org/MPL/2.0/.
//! Bounded CPU workers and awaitable, cooperatively cancellable jobs. No devices.
#![forbid(unsafe_code)]
pub mod graph;
pub mod profile;
pub mod table;
use anyhow::{Result, ensure};
use crossbeam_channel::{Sender, unbounded};
#[cfg(test)]
use crossbeam_channel::bounded;
use futures::channel::oneshot;
use serde::Serialize;
use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    thread::{self, JoinHandle},
};

thread_local! {
    static COMPLETION_DEADLINE: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

/// Opt an owner into a bounded completion quantum. Nested scopes can shorten
/// the deadline but cannot extend it. Workers do not inherit this scope.
pub fn with_completion_deadline<T>(deadline: std::time::Instant, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<std::time::Instant>);
    impl Drop for Reset {
        fn drop(&mut self) { COMPLETION_DEADLINE.with(|d| d.set(self.0)); }
    }
    let previous = COMPLETION_DEADLINE.with(|d| {
        let previous = d.get();
        d.set(Some(previous.map_or(deadline, |old| old.min(deadline))));
        previous
    });
    let _reset = Reset(previous);
    run()
}

#[cfg(not(target_arch = "wasm32"))]
struct CompletionWake(thread::Thread);
#[cfg(not(target_arch = "wasm32"))]
impl std::task::Wake for CompletionWake {
    fn wake(self: Arc<Self>) { self.0.unpark(); }
    fn wake_by_ref(self: &Arc<Self>) { self.0.unpark(); }
}
/// Backpressure: retry submission after queued/running work completes.
#[derive(Debug)]
pub struct CapacityExceeded;
impl std::fmt::Display for CapacityExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("task pool capacity exceeded; retry later")
    }
}
impl std::error::Error for CapacityExceeded {}
#[cfg(all(target_arch = "wasm32", feature = "web-threads", not(target_feature = "atomics")))]
compile_error!("web-threads requires an atomics-enabled std; use tools/web_host.py build");
#[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
static BROWSER_THREADS: AtomicUsize = AtomicUsize::new(0);
/// Publish a successfully initialized host-owned Rayon worker pool. Native
/// pools retain their own system threads; no JS/GPU objects enter these jobs.
#[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
pub fn initialize_browser_workers(count: usize) -> Result<()> {
    ensure!((2..=64).contains(&count), "browser pool requires 2..64 workers");
    ensure!(rayon::current_num_threads() == count, "browser worker count mismatch");
    BROWSER_THREADS.compare_exchange(0, count, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| anyhow::anyhow!("browser workers already initialized"))?;
    Ok(())
}
/// Actual shared CPU worker count, zero in the cooperative browser backend.
#[cfg(target_arch = "wasm32")]
pub fn browser_workers() -> usize {
    #[cfg(feature = "web-threads")]
    { BROWSER_THREADS.load(Ordering::Acquire) }
    #[cfg(not(feature = "web-threads"))]
    { 0 }
}
static NEXT_POOL: AtomicU64 = AtomicU64::new(1);
thread_local! {static WORKER:Cell<u64>=const {Cell::new(0)};}

/// Host-managed backing byte span `(file_id, offset, len)` eligible for
/// non-blocking async prefetch before a cooperative browser worker job runs.
pub type PrefetchSpan = (u32, u64, u64);

/// Synchronous check whether `[offset, offset + len)` of `file_id` is already
/// resident in the host's local cache (zero blocking I/O).
pub type RangeCachedFn = Box<dyn Fn(u32, u64, u64) -> bool + 'static>;

/// Non-blocking Future warming `[offset, offset + len)` of `file_id` into the
/// host's local cache so subsequent reads do not block the worker thread.
pub type RangePrefetchFn =
    Box<dyn Fn(u32, u64, u64) -> Pin<Box<dyn Future<Output = ()> + 'static>> + 'static>;

/// Browser host hooks enabling cooperative single-threaded `wasm32` task pools
/// to await remote/WAN range prefetches before running synchronous asset jobs.
pub struct BrowserPrefetchHooks {
    pub is_cached: RangeCachedFn,
    pub prefetch: RangePrefetchFn,
}

#[cfg(any(
    all(target_arch = "wasm32", not(feature = "web-threads")),
    test
))]
mod prefetch_hooks {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static HOOKS: RefCell<Option<BrowserPrefetchHooks>> = const { RefCell::new(None) };
    }

    pub(super) fn install(hooks: BrowserPrefetchHooks) {
        HOOKS.with(|cell| {
            *cell.borrow_mut() = Some(hooks);
        });
    }

    #[cfg(test)]
    pub(super) fn clear() {
        HOOKS.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }

    pub(super) fn is_cached(file_id: u32, offset: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        HOOKS.with(|cell| {
            cell.borrow()
                .as_ref()
                .map_or(true, |h| (h.is_cached)(file_id, offset, len))
        })
    }

    pub(super) fn begin_prefetch(
        file_id: u32,
        offset: u64,
        len: u64,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + 'static>>> {
        if len == 0 {
            return None;
        }
        HOOKS.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|h| (h.prefetch)(file_id, offset, len))
        })
    }
}

/// Register host-side async range-prefetch hooks for the cooperative single-
/// threaded browser runtime. No-op on native and `web-threads` builds.
pub fn install_browser_prefetch_hooks(hooks: BrowserPrefetchHooks) {
    #[cfg(any(
        all(target_arch = "wasm32", not(feature = "web-threads")),
        test
    ))]
    prefetch_hooks::install(hooks);
    #[cfg(not(any(
        all(target_arch = "wasm32", not(feature = "web-threads")),
        test
    )))]
    let _ = hooks;
}

/// Returns `true` when `[offset, offset + len)` of `file_id` is already cached
/// locally (or when no browser prefetch hooks are installed / on native hosts).
pub fn is_range_cached(file_id: u32, offset: u64, len: u64) -> bool {
    #[cfg(any(
        all(target_arch = "wasm32", not(feature = "web-threads")),
        test
    ))]
    {
        prefetch_hooks::is_cached(file_id, offset, len)
    }
    #[cfg(not(any(
        all(target_arch = "wasm32", not(feature = "web-threads")),
        test
    )))]
    {
        let _ = (file_id, offset, len);
        true
    }
}

/// Fire-and-forget non-blocking prefetch hint for streaming consumers (such as
/// wasm32 media lookahead or audio trailer pre-warming). No-op when already
/// cached or on native / `web-threads` builds.
pub fn trigger_prefetch_range(file_id: u32, offset: u64, len: u64) {
    #[cfg(all(target_arch = "wasm32", not(feature = "web-threads")))]
    {
        if len > 0
            && !prefetch_hooks::is_cached(file_id, offset, len)
            && let Some(fut) = prefetch_hooks::begin_prefetch(file_id, offset, len)
        {
            wasm_bindgen_futures::spawn_local(fut);
        }
    }
    #[cfg(not(all(target_arch = "wasm32", not(feature = "web-threads"))))]
    let _ = (file_id, offset, len);
}

#[cfg(all(target_arch = "wasm32", not(feature = "web-threads")))]
mod browser_pump {
    use super::{Job, WORKER};
    use std::{
        cell::RefCell,
        collections::{BTreeMap, VecDeque},
        time::Duration,
    };

    #[derive(Default)]
    struct State {
        pools: BTreeMap<u64, VecDeque<Job>>,
        order: VecDeque<u64>,
        scheduled: bool,
    }

    thread_local! {
        static QUEUE: RefCell<State> = RefCell::new(State::default());
    }

    pub(super) fn enqueue(pool: u64, job: Job) {
        let should_schedule = QUEUE.with(|cell| {
            let mut state = cell.borrow_mut();
            let q = state.pools.entry(pool).or_default();
            let was_empty = q.is_empty();
            q.push_back(job);
            if was_empty {
                state.order.push_back(pool);
            }
            if !state.scheduled {
                state.scheduled = true;
                true
            } else {
                false
            }
        });
        if should_schedule {
            schedule_turn();
        }
    }

    fn pop_next() -> Option<(u64, Job)> {
        QUEUE.with(|cell| {
            let mut state = cell.borrow_mut();
            while let Some(pool) = state.order.pop_front() {
                if let Some(q) = state.pools.get_mut(&pool) {
                    if let Some(job) = q.pop_front() {
                        if !q.is_empty() {
                            state.order.push_back(pool);
                        } else {
                            state.pools.remove(&pool);
                        }
                        return Some((pool, job));
                    }
                }
                state.pools.remove(&pool);
            }
            None
        })
    }

    pub(super) fn run_one() -> bool {
        let Some((pool, job)) = pop_next() else {
            return false;
        };
        let previous = WORKER.with(|v| v.replace(pool));
        job();
        WORKER.with(|v| v.set(previous));
        true
    }

    fn schedule_turn() {
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::TimeoutFuture::new(0).await;
            let start = web_time::Instant::now();
            // Run at least one job per turn so progress is guaranteed, then
            // yield back to the Worker event loop (rAF & input messages) once
            // the 8 ms cooperative slice is spent.
            const SLICE: Duration = Duration::from_millis(8);
            while let Some((pool, job)) = pop_next() {
                let previous = WORKER.with(|v| v.replace(pool));
                job();
                WORKER.with(|v| v.set(previous));
                if start.elapsed() >= SLICE {
                    break;
                }
            }
            let more = QUEUE.with(|cell| {
                let mut state = cell.borrow_mut();
                if state.order.is_empty() {
                    state.scheduled = false;
                    false
                } else {
                    true
                }
            });
            if more {
                schedule_turn();
            }
        });
    }
}
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub fn check(&self) -> Result<()> {
        ensure!(!self.is_cancelled(), "task cancelled");
        Ok(())
    }
}
#[derive(Default)]
struct Counters {
    outstanding: AtomicUsize,
    reserved: AtomicUsize,
    running: AtomicUsize,
    completed: AtomicU64,
    cancelled: AtomicU64,
    panicked: AtomicU64,
    rejected: AtomicU64,
}
#[derive(Clone, Debug, Serialize)]
pub struct TaskStats {
    pub workers: usize,
    pub capacity: usize,
    pub outstanding: usize,
    /// Admitted slots not yet submitted; dropping a permit releases its slot.
    pub reserved: usize,
    pub running: usize,
    pub completed: u64,
    pub cancelled: u64,
    pub panicked: u64,
    pub rejected: u64,
}
type Job = Box<dyn FnOnce() + Send + 'static>;
#[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
#[derive(Default)]
struct BrowserDispatch { jobs: std::collections::VecDeque<Job>, busy: usize }
struct Owner {
    id: u64,
    sender: Option<Sender<Job>>,
    workers: Vec<JoinHandle<()>>,
    counts: Arc<Counters>,
    capacity: usize,
    #[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
    dispatch: std::sync::Mutex<BrowserDispatch>,
    #[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
    parallelism: usize,
}
#[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
fn dispatch_browser(owner: Arc<Owner>, job: Job) {
    let start = {
        let mut state = owner.dispatch.lock().unwrap();
        state.jobs.push_back(job);
        if state.busy < owner.parallelism {
            state.busy += 1;
            state.jobs.pop_front()
        } else { None }
    };
    if let Some(job) = start { run_browser_job(owner, job); }
}
#[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
fn run_browser_job(owner: Arc<Owner>, job: Job) {
    rayon::spawn(move || {
        let previous = WORKER.with(|v| v.replace(owner.id));
        job();
        WORKER.with(|v| v.set(previous));
        let next = {
            let mut state = owner.dispatch.lock().unwrap();
            let next = state.jobs.pop_front();
            if next.is_none() { state.busy -= 1; }
            next
        };
        if let Some(job) = next { run_browser_job(owner, job); }
    });
}
impl Drop for Owner {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
        self.sender.take();
        let current = thread::current().id();
        for worker in self.workers.drain(..) {
            if worker.thread().id() != current {
                let _ = worker.join();
            }
        }
        }
    }
}
/// Cloneable pool. Capacity bounds reserved + queued + running work.
#[derive(Clone)]
pub struct TaskPool(Arc<Owner>);
impl TaskPool {
    pub fn new(name: &str, workers: usize, capacity: usize) -> Result<Self> {
        ensure!(
            (1..=64).contains(&workers) && capacity >= workers && capacity <= 65536,
            "invalid task pool limits"
        );
        let id = NEXT_POOL.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_arch = "wasm32")]
        {
            let _ = name;
            #[cfg(feature = "web-threads")]
            ensure!(browser_workers() >= 2, "initialize browser CPU workers before constructing engine task pools");
            // Threaded builds dispatch through the initialized shared pool;
            // the optional cooperative backend defers jobs to timer turns.
            Ok(Self(Arc::new(Owner { id, sender: None, workers: Vec::new(), counts: Arc::new(Counters::default()), capacity,
                #[cfg(feature = "web-threads")]
                dispatch: Default::default(),
                #[cfg(feature = "web-threads")]
                parallelism: workers.min(browser_workers()),
            })))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
        // `reserve` admits at most `capacity` outstanding jobs, so the queue
        // needs no preallocated slots of its own (a bounded channel reserves
        // all of them up front: ~2 MiB for a 65536-job pool).
        let (tx, rx) = unbounded::<Job>();
        let counts = Arc::new(Counters::default());
        let mut handles = vec![];
        for index in 0..workers {
            let worker_rx = rx.clone();
            match thread::Builder::new()
                .name(format!("crysirror-{name}-{index}"))
                .spawn(move || {
                    WORKER.with(|v| v.set(id));
                    while let Ok(job) = worker_rx.recv() {
                        job();
                    }
                }) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    drop(tx);
                    drop(rx);
                    for h in handles {
                        let _ = h.join();
                    }
                    return Err(e.into());
                }
            }
        }
        Ok(Self(Arc::new(Owner {
            id,
            sender: Some(tx),
            workers: handles,
            counts,
            capacity,
        })))
        }
    }
    /// Reserve admission before moving a resource into a job. A rejected
    /// reservation leaves the caller's decoder/buffer ownership intact.
    pub fn reserve(&self) -> Result<TaskPermit> {
        let c = &self.0.counts;
        if c.outstanding
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.0.capacity).then_some(n + 1)
            })
            .is_err()
        {
            c.rejected.fetch_add(1, Ordering::Relaxed);
            return Err(CapacityExceeded.into());
        }
        c.reserved.fetch_add(1, Ordering::AcqRel);
        Ok(TaskPermit {
            pool: self.clone(),
            submitted: false,
        })
    }
    pub fn spawn<T: Send + 'static>(
        &self,
        work: impl FnOnce(Cancellation) -> Result<T> + Send + 'static,
    ) -> Result<Task<T>> {
        self.reserve()?.spawn(work)
    }
    /// Spawn a task that reads from an optional host-backed byte range `span`.
    /// On single-threaded `wasm32`, if `span` is not yet cached locally, the
    /// host prefetch Future is awaited via `spawn_local` *before* enqueueing
    /// `work` onto `browser_pump`, preventing synchronous `Atomics.wait` stalls
    /// on the Core Worker. Zero-cost alias to `spawn` on native/threaded hosts.
    pub fn spawn_with_prefetch<T: Send + 'static>(
        &self,
        span: Option<PrefetchSpan>,
        work: impl FnOnce(Cancellation) -> Result<T> + Send + 'static,
    ) -> Result<Task<T>> {
        self.reserve()?.spawn_with_prefetch(span, work)
    }
    pub fn stats(&self) -> TaskStats {
        let c = &self.0.counts;
        TaskStats {
            workers: {
                #[cfg(target_arch = "wasm32")]
                {
                    #[cfg(feature = "web-threads")]
                    { self.0.parallelism }
                    #[cfg(not(feature = "web-threads"))]
                    { 0 }
                }
                #[cfg(not(target_arch = "wasm32"))]
                { self.0.workers.len() }
            },
            capacity: self.0.capacity,
            outstanding: c.outstanding.load(Ordering::Acquire),
            reserved: c.reserved.load(Ordering::Acquire),
            running: c.running.load(Ordering::Acquire),
            completed: c.completed.load(Ordering::Relaxed),
            cancelled: c.cancelled.load(Ordering::Relaxed),
            panicked: c.panicked.load(Ordering::Relaxed),
            rejected: c.rejected.load(Ordering::Relaxed),
        }
    }
}

/// Execute at most one queued cooperative browser task synchronously on the
/// calling thread. Returns `false` on native or threaded builds, or when the
/// cooperative queue is empty.
pub fn pump_browser_one() -> bool {
    #[cfg(all(target_arch = "wasm32", not(feature = "web-threads")))]
    {
        browser_pump::run_one()
    }
    #[cfg(not(all(target_arch = "wasm32", not(feature = "web-threads"))))]
    {
        false
    }
}
/// One admitted slot, owned by the submitter until consumed or dropped.
/// It keeps the pool alive. An unused permit releases admission; final pool
/// shutdown still follows the pool owner's join contract.
pub struct TaskPermit {
    pool: TaskPool,
    submitted: bool,
}
impl TaskPermit {
    pub fn spawn<T: Send + 'static>(
        self,
        work: impl FnOnce(Cancellation) -> Result<T> + Send + 'static,
    ) -> Result<Task<T>> {
        self.spawn_with_prefetch(None, work)
    }
    pub fn spawn_with_prefetch<T: Send + 'static>(
        mut self,
        span: Option<PrefetchSpan>,
        work: impl FnOnce(Cancellation) -> Result<T> + Send + 'static,
    ) -> Result<Task<T>> {
        let c = self.pool.0.counts.clone();
        let cancel = Cancellation::default();
        let token = cancel.clone();
        let (tx, rx) = oneshot::channel();
        let counts = c.clone();
        let job: Job = Box::new(move || {
            counts.running.fetch_add(1, Ordering::AcqRel);
            let result = if token.is_cancelled() {
                Err(anyhow::anyhow!("task cancelled"))
            } else {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(token.clone())))
                {
                    Ok(v) => v,
                    Err(_) => {
                        counts.panicked.fetch_add(1, Ordering::Relaxed);
                        Err(anyhow::anyhow!("worker task panicked"))
                    }
                }
            };
            let result = if token.is_cancelled() {
                counts.cancelled.fetch_add(1, Ordering::Relaxed);
                Err(anyhow::anyhow!("task cancelled"))
            } else {
                result
            };
            counts.running.fetch_sub(1, Ordering::AcqRel);
            counts.outstanding.fetch_sub(1, Ordering::AcqRel);
            counts.completed.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(result);
        });
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = span;
            if self.pool.0.sender.as_ref().unwrap().try_send(job).is_err() {
                c.rejected.fetch_add(1, Ordering::Relaxed);
                anyhow::bail!("task pool is closed");
            }
        }
        #[cfg(all(target_arch = "wasm32", feature = "web-threads"))]
        {
            let _ = span;
            dispatch_browser(self.pool.0.clone(), job);
        }
        #[cfg(all(target_arch = "wasm32", not(feature = "web-threads")))]
        {
            let pool_id = self.pool.0.id;
            if let Some((file_id, offset, len)) = span
                && len > 0
                && !prefetch_hooks::is_cached(file_id, offset, len)
                && let Some(fut) = prefetch_hooks::begin_prefetch(file_id, offset, len)
            {
                let cancel_pre = cancel.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    if !cancel_pre.is_cancelled() {
                        fut.await;
                    }
                    if cancel_pre.is_cancelled() {
                        // Run cancelled fast-path immediately so `outstanding`
                        // and `cancelled` counters settle cleanly.
                        job();
                    } else {
                        browser_pump::enqueue(pool_id, job);
                    }
                });
            } else {
                browser_pump::enqueue(pool_id, job);
            }
        }
        self.submitted = true;
        c.reserved.fetch_sub(1, Ordering::AcqRel);
        Ok(Task {
            receiver: rx,
            cancel,
            pool: self.pool.0.id,
            finished: false,
        })
    }
}
impl Drop for TaskPermit {
    fn drop(&mut self) {
        if !self.submitted {
            self.pool.0.counts.reserved.fetch_sub(1, Ordering::AcqRel);
            self.pool
                .0
                .counts
                .outstanding
                .fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Real Future: polling never blocks. Dropping it requests cancellation.
/// `wait` is an explicit offline/frame-barrier operation, forbidden inside its own pool.
pub struct Task<T> {
    receiver: oneshot::Receiver<Result<T>>,
    cancel: Cancellation,
    pool: u64,
    finished: bool,
}
impl<T> Task<T> {
    pub fn cancel(&self) {
        self.cancel.cancel()
    }
    pub fn try_take(&mut self) -> Result<Option<T>> {
        ensure!(!self.finished, "task result already consumed");
        match self.receiver.try_recv() {
            Ok(None) => Ok(None),
            Ok(Some(result)) => {
                self.finished = true;
                result.map(Some)
            }
            Err(_) => {
                self.finished = true;
                anyhow::bail!("task worker disconnected")
            }
        }
    }
    /// Outside an explicit owner quantum this is `try_take`. Inside one,
    /// completion wakes the parked owner immediately, up to the shared
    /// deadline. No spin, worker-side self-wait or browser blocking occurs.
    pub fn poll_owner(&mut self) -> Result<Option<T>> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(deadline) = COMPLETION_DEADLINE.with(Cell::get) {
            ensure!(!WORKER.with(|v| v.get() == self.pool), "cannot block a worker on its own task pool");
            let waker = std::task::Waker::from(Arc::new(CompletionWake(thread::current())));
            let mut context = Context::from_waker(&waker);
            loop {
                match Pin::new(&mut *self).poll(&mut context) {
                    Poll::Ready(result) => return result.map(Some),
                    Poll::Pending => {
                        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() { return Ok(None); }
                        thread::park_timeout(remaining);
                    }
                }
            }
        }
        self.try_take()
    }
    pub fn wait(self) -> Result<T> {
        ensure!(
            !WORKER.with(|v| v.get() == self.pool),
            "cannot block a worker on its own task pool"
        );
        #[cfg(not(target_arch = "wasm32"))]
        { futures::executor::block_on(self) }
        #[cfg(target_arch = "wasm32")]
        { anyhow::bail!("blocking task waits are unavailable in browsers; poll or await completion") }
    }
}
impl<T> Future for Task<T> {
    type Output = Result<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.finished {
            return Poll::Ready(Err(anyhow::anyhow!("task result already consumed")));
        }
        match Pin::new(&mut self.receiver).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(v) => {
                self.finished = true;
                Poll::Ready(v.unwrap_or_else(|_| Err(anyhow::anyhow!("task worker disconnected"))))
            }
        }
    }
}
impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel.cancel()
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    #[test]
    fn reservations_preserve_caller_ownership_on_backpressure() {
        let pool = TaskPool::new("permit", 1, 1).unwrap();
        let permit = pool.reserve().unwrap();
        assert_eq!(pool.stats().reserved, 1);
        let mut owned = Some(String::from("decoder"));
        match pool.reserve() {
            Err(e) => assert!(e.is::<CapacityExceeded>()),
            Ok(p) => {
                let value = owned.take().unwrap();
                let _ = p.spawn(move |_| Ok(value));
                panic!("must reject before capture");
            }
        }
        assert_eq!(owned.as_deref(), Some("decoder"));
        drop(permit);
        assert_eq!(pool.stats().outstanding, 0);
        assert_eq!(pool.stats().reserved, 0);
        let value = owned.take().unwrap();
        assert_eq!(
            pool.reserve()
                .unwrap()
                .spawn(move |_| Ok(value))
                .unwrap()
                .wait()
                .unwrap(),
            "decoder"
        );
        assert_eq!(pool.stats().outstanding, 0);
    }
    #[test]
    fn two_jobs_run_concurrently_and_futures_wake() {
        let pool = TaskPool::new("test", 2, 4).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let jobs: Vec<_> = (0..2)
            .map(|_| {
                let b = barrier.clone();
                pool.spawn(move |_| {
                    b.wait();
                    Ok(thread::current().id())
                })
                .unwrap()
            })
            .collect();
        barrier.wait();
        let mut ids = jobs
            .into_iter()
            .map(|j| futures::executor::block_on(j).unwrap());
        assert_ne!(ids.next(), ids.next());
        assert_eq!(pool.stats().completed, 2);
    }
    #[test]
    fn bounded_cancel_and_panic_do_not_kill_workers() {
        let pool = TaskPool::new("test", 1, 2).unwrap();
        let (ready, started) = bounded(1);
        let (gate, release) = bounded(1);
        let a = pool
            .spawn(move |_| {
                ready.send(()).unwrap();
                release.recv().unwrap();
                Ok(1)
            })
            .unwrap();
        started.recv().unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let b = pool
            .spawn(move |_| {
                flag.store(true, Ordering::Relaxed);
                Ok(2)
            })
            .unwrap();
        assert!(pool.spawn(|_| Ok(3)).is_err());
        b.cancel();
        gate.send(()).unwrap();
        assert_eq!(a.wait().unwrap(), 1);
        assert!(b.wait().is_err());
        assert!(!ran.load(Ordering::Relaxed));
        assert!(
            pool.spawn::<()>(|_| panic!("fixture"))
                .unwrap()
                .wait()
                .is_err()
        );
        assert_eq!(pool.spawn(|_| Ok(4)).unwrap().wait().unwrap(), 4);
        assert_eq!(pool.stats().outstanding, 0);
    }
    #[test]
    fn nested_wait_is_rejected_instead_of_deadlocking() {
        let pool = TaskPool::new("test", 1, 4).unwrap();
        let nested = pool.clone();
        assert!(
            pool.spawn(move |_| nested.spawn(|_| Ok(1))?.wait())
                .unwrap()
                .wait()
                .is_err()
        );
    }
    #[test]
    fn prefetch_hooks_warm_fast_path_and_cold_async_wait_ordering() {
        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                prefetch_hooks::clear();
            }
        }
        let _guard = HookGuard;
        // Default (unregistered) reports all ranges cached.
        assert!(is_range_cached(7, 1024, 4096));

        let prefetch_calls = Arc::new(AtomicUsize::new(0));
        let warm_gate = Arc::new(AtomicBool::new(false));
        let calls_ref = prefetch_calls.clone();
        let gate_ref = warm_gate.clone();
        install_browser_prefetch_hooks(BrowserPrefetchHooks {
            is_cached: Box::new(move |file_id, offset, len| {
                // Span on file 1 is warm; file 2 is cold until gate flips.
                file_id == 1 || (file_id == 2 && offset == 512 && len == 256 && gate_ref.load(Ordering::Acquire))
            }),
            prefetch: Box::new(move |file_id, offset, len| {
                calls_ref.fetch_add(1, Ordering::AcqRel);
                let gate = warm_gate.clone();
                Box::pin(async move {
                    if file_id == 2 && offset == 512 && len == 256 {
                        gate.store(true, Ordering::Release);
                    }
                })
            }),
        });

        // Warm span: cached immediately, prefetch hook must not be invoked.
        assert!(is_range_cached(1, 0, 1024));
        assert_eq!(prefetch_calls.load(Ordering::Acquire), 0);

        // Cold span: reports uncached until its prefetch Future resolves.
        assert!(!is_range_cached(2, 512, 256));
        let fut = prefetch_hooks::begin_prefetch(2, 512, 256).expect("cold prefetch future");
        assert_eq!(prefetch_calls.load(Ordering::Acquire), 1);
        assert!(!is_range_cached(2, 512, 256));
        futures::executor::block_on(fut);
        assert!(is_range_cached(2, 512, 256));

        // Zero-length spans are always treated as cached with no prefetch.
        assert!(is_range_cached(2, 999, 0));
        assert!(prefetch_hooks::begin_prefetch(2, 999, 0).is_none());

        // TaskPool::spawn_with_prefetch and OperationTable::submit_deferred_with_prefetch
        // execute cleanly and settle all accounting counters.
        let pool = TaskPool::new("prefetch-test", 1, 4).unwrap();
        let val = pool
            .spawn_with_prefetch(Some((2, 512, 256)), |_| Ok(42u32))
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(val, 42);
        let mut table = crate::table::OperationTable::<u32>::default();
        let ticket = table
            .submit_deferred_with_prefetch(1, 0, "prefetch_op", &pool, Some((1, 0, 1024)), |_| {
                Ok(99)
            })
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let out = loop {
            if let Some(v) = table.take(1, 0, ticket).unwrap() {
                break v;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(out, 99);
        assert_eq!(pool.stats().outstanding, 0);
    }
}
