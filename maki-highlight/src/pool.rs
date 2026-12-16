//! Runs syntect on one dedicated thread to bound its regex cache memory.
//!
//! The cache is not syntect's own, it is regex-automata's `Pool<Cache>`. When a
//! thread wants to highlight while another already holds the cache, it gets a
//! fresh set of its own, one per compiled `Regex` in the syntax, and that memory
//! is never given back, not even when the thread exits. It is charged per
//! language too: against a warmed `SyntaxSet` every extra concurrent thread
//! retains about 2.7 MB for `rust` and 1.7 MB for `markdown`, so a session
//! touching several syntaxes pays the bill several times. Nothing caps the
//! total: the 8 stacks the pool keeps per regex only spread contention, each
//! one is an uncapped `Vec`, so every thread that ever contended stays charged.
//! That is how the old render pool, which let workers idle out and respawn
//! every 5s, ended a session at +113 MB after 48 threads had come and gone one
//! at a time.
//!
//! Compiling a syntax's regexes the first time costs a further ~10 MB, but that
//! one is global and paid once, so no amount of single-threading wins it back.
//!
//! One thread also means one line for everyone. Resuming a big session once
//! queued thousands of restore jobs there, and the live transcript waited
//! behind all of them. That is why the thread serves two [`Lane`]s, and why
//! both queues are bounded: a restore burst cannot stall the transcript
//! forever, because the oldest job nobody awaits is dropped.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;

use tokio::sync::oneshot;
use tracing::{debug, error};

const UNKNOWN_PANIC: &str = "<non-string panic payload>";
const HIGHLIGHT_THREAD: &str = "highlight";
const THREAD_GONE: &str = "the highlight thread is gone";

/// Max jobs a highlight lane holds. Beyond it the oldest job nobody awaits is
/// dropped, so a restore burst cannot stall the transcript indefinitely.
const MAX_QUEUED: usize = 256;
/// Max jobs a `job_thread` queue holds. Those callers are fire-and-forget, so
/// the oldest is dropped on overflow too.
const MAX_QUEUED_PER_THREAD: usize = 64;

pub type Job = Box<dyn FnOnce() + Send + 'static>;

/// Which lane a highlight job waits in, in the order the thread serves them:
/// Foreground first, Background only when nothing else waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    Foreground,
    Background,
}

static LANES: LazyLock<Arc<Lanes>> = LazyLock::new(lanes_thread);

/// A job and whether an awaiter is waiting on it. A pinned job must never be
/// dropped: dropping it would strand the one-shot its caller is awaiting.
struct Entry {
    job: Job,
    pinned: bool,
}

/// One bounded queue. `push` evicts the oldest droppable entry when full; a
/// pinned newcomer is always accepted because an awaiter cannot be left
/// hanging.
struct Queue {
    jobs: VecDeque<Entry>,
    cap: usize,
}

impl Queue {
    fn new(cap: usize) -> Self {
        Self {
            jobs: VecDeque::with_capacity(cap),
            cap,
        }
    }

    fn push(&mut self, entry: Entry) {
        if self.jobs.len() < self.cap {
            self.jobs.push_back(entry);
            return;
        }
        if let Some(index) = self.jobs.iter().position(|entry| !entry.pinned) {
            // Evict the oldest job nobody awaits, keeping the newcomer.
            let evicted = self.jobs.remove(index).expect("index found");
            debug!("dropped queued job to make room for another");
            drop(evicted.job);
            self.jobs.push_back(entry);
            return;
        }
        if entry.pinned {
            // Full of waited-on work: the cap is exceeded rather than dropping
            // an await, which would hang the caller forever.
            self.jobs.push_back(entry);
        } else {
            debug!("dropped droppable job, queue full of pinned work");
        }
    }

    fn pop(&mut self) -> Option<Job> {
        self.jobs.pop_front().map(|entry| entry.job)
    }
}

struct Lanes {
    queues: Mutex<[Queue; 2]>,
    ready: Condvar,
}

impl Default for Lanes {
    fn default() -> Self {
        Self {
            queues: Mutex::new([
                Queue::new(MAX_QUEUED),
                Queue::new(MAX_QUEUED),
            ]),
            ready: Condvar::new(),
        }
    }
}

impl Lanes {
    fn lock(&self) -> MutexGuard<'_, [Queue; 2]> {
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, lane: Lane, entry: Entry) {
        self.lock()[lane as usize].push(entry);
        self.ready.notify_one();
    }

    fn next(&self) -> Job {
        let mut queues = self.lock();
        loop {
            if let Some(job) = queues.iter_mut().find_map(Queue::pop) {
                return job;
            }
            queues = self
                .ready
                .wait(queues)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn lanes_thread() -> Arc<Lanes> {
    let lanes = Arc::new(Lanes::default());
    let worker = Arc::clone(&lanes);
    spawn_named(HIGHLIGHT_THREAD, move || {
        loop {
            run_job(HIGHLIGHT_THREAD, worker.next());
        }
    });
    lanes
}

/// The bounded state shared by a fire-and-forget thread's senders and worker.
struct Inner {
    queue: Mutex<Queue>,
    ready: Condvar,
}

/// A bounded sender to a fire-and-forget thread. `send` pushes a job back;
/// when the queue is full the oldest job nobody awaits is evicted, so a burst
/// cannot grow without bound. Callers of [`job_thread`] fire-and-forget, so
/// every job here is droppable.
#[derive(Clone)]
pub struct JobQueue(Arc<Inner>);

impl JobQueue {
    fn new(cap: usize) -> Self {
        Self(Arc::new(Inner {
            queue: Mutex::new(Queue::new(cap)),
            ready: Condvar::new(),
        }))
    }

    /// Sends {job} to the worker thread. Returns true unless the job was
    /// dropped because the queue held only pinned work (never for callers
    /// here, whose jobs are all droppable).
    pub fn send(&self, job: Job) -> bool {
        let mut queue = self.0.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.push(Entry {
            job,
            pinned: false,
        });
        self.0.ready.notify_one();
        true
    }

    /// Sends {job} pinned: an awaiter relies on the runner, so it is never
    /// evicted even when the queue is full (the cap is exceeded rather than
    /// stranding the slot the runner holds).
    pub fn send_pinned(&self, job: Job) -> bool {
        let mut queue = self.0.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.push(Entry {
            job,
            pinned: true,
        });
        self.0.ready.notify_one();
        true
    }
}

impl Inner {
    fn pop(&self) -> Job {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(job) = queue.pop() {
                return job;
            }
            queue = self
                .ready
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn spawn_named(name: &str, body: impl FnOnce() + Send + 'static) {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .unwrap_or_else(|e| panic!("failed to spawn the {name} thread: {e}"));
}

fn run_job(thread_name: &str, job: Job) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(job)) {
        error!(thread = %thread_name, panic = panic_message(&*payload), "job panicked");
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or(UNKNOWN_PANIC)
}

/// Spawns a thread named {name} that runs the jobs sent to it one at a time,
/// in order. A job that panics is logged and the thread goes on with the next.
/// The queue is bounded to [`MAX_QUEUED_PER_THREAD`]: beyond it the oldest job
/// is dropped, safe because the callers are fire-and-forget.
pub fn job_thread(name: &str) -> JobQueue {
    let queue = JobQueue::new(MAX_QUEUED_PER_THREAD);
    let worker = Arc::clone(&queue.0);
    let thread_name = name.to_owned();
    spawn_named(name, move || loop {
        run_job(&thread_name, worker.pop());
    });
    queue
}

/// Runs `f` on the highlight thread and waits without occupying a blocking
/// worker. Dropping the future discards queued work; a job already running
/// cannot be interrupted.
///
/// This is a pinned job: the caller awaits it, so it is never evicted.
pub async fn run_async<T: Send + 'static>(lane: Lane, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (done_tx, done_rx) = oneshot::channel();
    LANES.push(
        lane,
        Entry {
            job: Box::new(move || {
                if !done_tx.is_closed() {
                    let _ = done_tx.send(catch_unwind(AssertUnwindSafe(f)));
                }
            }),
            pinned: true,
        },
    );
    match done_rx.await {
        Ok(Ok(value)) => value,
        Ok(Err(payload)) => resume_unwind(payload),
        Err(_) => panic!("{THREAD_GONE}"),
    }
}

/// Spawns fire-and-forget work on the highlight thread. Its job is droppable:
/// when the lane is full the oldest droppable job is evicted instead, so a
/// burst of unawaited work cannot stall the awaited transcript behind it.
pub fn spawn(f: impl FnOnce() + Send + 'static) {
    LANES.push(
        Lane::Foreground,
        Entry {
            job: Box::new(f),
            pinned: false,
        },
    );
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
        use std::task::{Context, Waker};
    use std::thread;

    use test_case::test_case;
    use tokio::task::JoinSet;

    use super::{Entry, Job, JobQueue, Lane, Lanes, Queue, panic_message, run_async, spawn};

    const PAYLOAD: usize = 41;
    const WAITERS: usize = 8;
    const BOOM: &str = "boom";

    fn counting(ran: &Arc<AtomicUsize>, expected: usize) -> Job {
        let ran = Arc::clone(ran);
        Box::new(move || assert_eq!(ran.load(Ordering::SeqCst), expected))
    }

    #[test_case(true; "cancelled")]
    #[test_case(false; "awaited")]
    #[tokio::test]
    async fn dropped_async_waiter_discards_queued_work(cancel: bool) {
        let (release_tx, release_rx) = channel::<()>();
        spawn(move || {
            let _ = release_rx.recv();
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let mut pending = Box::pin(run_async(Lane::Foreground, move || {
            count.fetch_add(1, Ordering::SeqCst);
            PAYLOAD
        }));
        let mut context = Context::from_waker(Waker::noop());
        assert!(pending.as_mut().poll(&mut context).is_pending());
        if cancel {
            drop(pending);
            release_tx.send(()).unwrap();
            run_async(Lane::Foreground, || ()).await;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        } else {
            release_tx.send(()).unwrap();
            assert_eq!(pending.await, PAYLOAD);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_foreground_job_jumps_queued_background_work() {
        let lanes = Lanes::default();
        let (ran_tx, ran_rx) = channel();
        for lane in [Lane::Background, Lane::Foreground] {
            let ran_tx = ran_tx.clone();
            lanes.push(
                lane,
                Entry {
                    job: Box::new(move || ran_tx.send(lane).unwrap()),
                    pinned: false,
                },
            );
        }
        lanes.next()();
        lanes.next()();
        assert_eq!(
            ran_rx.try_iter().collect::<Vec<_>>(),
            [Lane::Foreground, Lane::Background]
        );
    }

    #[tokio::test]
    async fn runs_job_and_returns_value() {
        assert_eq!(
            run_async(Lane::Foreground, || PAYLOAD + 1).await,
            PAYLOAD + 1
        );
    }

    #[tokio::test]
    async fn jobs_run_in_send_order() {
        let (ran_tx, ran_rx) = channel();
        for job in 0..WAITERS {
            let ran_tx = ran_tx.clone();
            spawn(move || ran_tx.send(job).unwrap());
        }
        run_async(Lane::Foreground, || ()).await;
        assert_eq!(
            ran_rx.try_iter().collect::<Vec<_>>(),
            (0..WAITERS).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn every_job_runs_on_one_thread() {
        let mut waiters = JoinSet::new();
        for _ in 0..WAITERS {
            waiters.spawn(run_async(Lane::Foreground, || thread::current().id()));
        }
        let ids = waiters.join_all().await;
        assert!(
            ids.windows(2).all(|w| w[0] == w[1]),
            "jobs ran on multiple threads: {ids:?}"
        );
    }

    #[tokio::test]
    async fn survives_a_panicking_job() {
        spawn(|| panic!("{BOOM}"));
        assert_eq!(run_async(Lane::Foreground, || PAYLOAD).await, PAYLOAD);
    }

    #[tokio::test]
    async fn run_async_resumes_the_job_panic() {
        let payload = tokio::spawn(run_async::<()>(Lane::Foreground, || panic!("{BOOM}")))
            .await
            .expect_err("job must panic")
            .into_panic();
        assert_eq!(panic_message(&*payload), BOOM);
    }

    #[test]
    fn a_burst_past_the_cap_drops_the_oldest_droppable_job() {
        let mut queue = Queue::new(3);
        // 2 droppable, 1 pinned, then a 4th droppable: the oldest droppable
        // (job 1) is evicted, the pinned job and the later droppables stay.
        let ran = Arc::new(AtomicUsize::new(0));
        queue.push(Entry {
            job: counting(&ran, 1),
            pinned: false,
        });
        queue.push(Entry {
            job: counting(&ran, 2),
            pinned: false,
        });
        queue.push(Entry {
            job: counting(&ran, 3),
            pinned: true,
        });
        queue.push(Entry {
            job: counting(&ran, 4),
            pinned: false,
        });
        assert_eq!(queue.jobs.len(), 3);
        let mut ids = Vec::new();
        while let Some(entry) = queue.jobs.pop_front() {
            ids.push(if entry.pinned { 'P' } else { 'd' });
            drop(entry.job);
        }
        // Job 1 (droppable) is gone; the pinned job 3 and droppables 2, 4 remain.
        assert_eq!(ids, ['d', 'P', 'd']);
        // None of the survivors ran yet, so no counter tripped.
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_job_someone_waits_on_is_never_dropped() {
        let mut queue = Queue::new(2);
        for _ in 0..100 {
            queue.push(Entry {
                job: Box::new(|| {}),
                pinned: true,
            });
        }
        assert_eq!(queue.jobs.len(), 100, "pinned jobs are never evicted");
    }

    #[test]
    fn a_full_queue_of_waited_on_jobs_still_accepts_new_comers() {
        let mut queue = Queue::new(2);
        for _ in 0..3 {
            queue.push(Entry {
                job: Box::new(|| {}),
                pinned: true,
            });
        }
        assert_eq!(queue.jobs.len(), 3);
    }

    #[test]
    fn a_droppable_evicts_when_the_queue_is_full() {
        let mut queue = Queue::new(2);
        for _ in 0..5 {
            queue.push(Entry {
                job: Box::new(|| {}),
                pinned: false,
            });
        }
        assert_eq!(queue.jobs.len(), 2);
    }

    #[test]
    fn job_thread_keeps_its_queue_bounded() {
        let queue: JobQueue = super::job_thread("test-bounded");
        // Push past the per-thread cap; the queue must never exceed it.
        for _ in 0..200 {
            assert!(queue.send(Box::new(|| {})));
        }
        // The worker drains concurrently, so the buffer may be empty or capped,
        // never larger than MAX_QUEUED_PER_THREAD.
        let cap = super::MAX_QUEUED_PER_THREAD;
        let len = queue.0.queue.lock().unwrap().jobs.len();
        assert!(len <= cap, "queue exceeded cap: {len} > {cap}");
    }

    #[test]
    fn queue_never_panics_on_eviction() {
        let mut queue = Queue::new(1);
        for _ in 0..1000 {
            queue.push(Entry {
                job: Box::new(|| {}),
                pinned: false,
            });
        }
        assert_eq!(queue.jobs.len(), 1);
    }
}
