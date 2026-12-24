//! Queues tool-content rendering and lets callers discard stale results by ID.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::components::code_view::{self, RenderLimits};
use maki_agent::{ToolInput, ToolOutput};
use ratatui::text::Line;

pub struct RenderResult {
    pub id: u64,
    pub lines: Vec<Line<'static>>,
    pub cancelled: bool,
}

static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(0);

struct InflightGuard {
    inflight: Arc<AtomicUsize>,
    result_tx: Sender<RenderResult>,
    id: u64,
    completed: bool,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let cancelled = RenderResult {
            id: self.id,
            lines: Vec::new(),
            cancelled: true,
        };
        if self.result_tx.send(cancelled).is_err() {
            self.inflight.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl InflightGuard {
    fn mark_sent(mut self) {
        self.completed = true;
    }
}

pub struct RenderWorker {
    result_tx: Sender<RenderResult>,
    result_rx: Receiver<RenderResult>,
    /// Submitted jobs that have not been received yet. Lets callers decide
    /// whether a chat can be skipped without polling the worker every frame.
    inflight: Arc<AtomicUsize>,
}

impl RenderWorker {
    pub fn new() -> Self {
        let (result_tx, result_rx) = channel();
        Self {
            result_tx,
            result_rx,
            inflight: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn send(
        &self,
        tool_input: Option<Arc<ToolInput>>,
        tool_output: Option<Arc<ToolOutput>>,
        limits: RenderLimits,
    ) -> u64 {
        let id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
        self.inflight.fetch_add(1, Ordering::Relaxed);
        let guard = InflightGuard {
            inflight: Arc::clone(&self.inflight),
            result_tx: self.result_tx.clone(),
            id,
            completed: false,
        };
        maki_highlight::pool::spawn(move || {
            let content = code_view::render_tool_content(
                tool_input.as_deref(),
                tool_output.as_deref(),
                true,
                limits,
            );
            if guard
                .result_tx
                .send(RenderResult {
                    id,
                    lines: content.lines,
                    cancelled: false,
                })
                .is_ok()
            {
                guard.mark_sent();
            }
        });
        id
    }

    pub fn try_recv(&self) -> Option<RenderResult> {
        let result = self.result_rx.try_recv().ok();
        if result.is_some() {
            self.inflight.fetch_sub(1, Ordering::Relaxed);
        }
        result
    }

    /// Jobs submitted but not yet received. Approximate under concurrent
    /// senders, but only used to decide whether a tick is worthwhile.
    pub fn has_pending(&self) -> bool {
        self.inflight.load(Ordering::Relaxed) > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, Instant};

    use crate::components::code_view::SectionFlags;

    /// The highlight pool is process-global and shared with every other test in
    /// this binary, so a job can queue behind unrelated work under nextest.
    const RESULT_TIMEOUT: Duration = Duration::from_secs(60);
    const OUTPUT_LIMIT: usize = 64;
    const NO_RESULT: &str = "shared pool never returned the job";
    const UNEXPECTED_RESULT: &str = "worker received a result it did not submit";

    fn recv_result(worker: &RenderWorker) -> RenderResult {
        worker
            .result_rx
            .recv_timeout(RESULT_TIMEOUT)
            .expect(NO_RESULT)
    }

    fn limits() -> RenderLimits {
        RenderLimits::new(SectionFlags::default(), OUTPUT_LIMIT)
    }

    #[test]
    fn empty_jobs_round_trip_through_the_shared_pool() {
        let worker = RenderWorker::new();
        let id = worker.send(None, None, limits());

        assert_eq!(recv_result(&worker).id, id);
    }

    #[test]
    fn results_route_back_to_the_submitting_worker_with_its_own_id() {
        let first = RenderWorker::new();
        let second = RenderWorker::new();

        let first_id = first.send(None, None, limits());
        let second_id = second.send(None, None, limits());
        assert_ne!(first_id, second_id);

        assert_eq!(recv_result(&first).id, first_id);
        assert_eq!(recv_result(&second).id, second_id);

        // Both jobs have completed by now, so a stray result would already be queued.
        assert!(first.try_recv().is_none(), "{UNEXPECTED_RESULT}");
        assert!(second.try_recv().is_none(), "{UNEXPECTED_RESULT}");
    }

    #[test]
    fn drained_results_clear_pending_state() {
        let worker = RenderWorker::new();
        let id = worker.send(None, None, limits());
        let deadline = Instant::now() + RESULT_TIMEOUT;

        loop {
            if let Some(result) = worker.try_recv() {
                assert_eq!(result.id, id);
                break;
            }
            assert!(Instant::now() < deadline, "{NO_RESULT}");
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(!worker.has_pending());
    }

    #[test]
    fn dropped_guard_without_receiver_decrements_inflight() {
        let inflight = Arc::new(AtomicUsize::new(1));
        let (result_tx, result_rx) = channel::<RenderResult>();
        drop(result_rx);
        let guard = InflightGuard {
            inflight: Arc::clone(&inflight),
            result_tx,
            id: 1,
            completed: false,
        };

        drop(guard);

        assert_eq!(inflight.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dropped_guard_queues_cancellation_until_drain() {
        let worker = RenderWorker::new();
        worker.inflight.fetch_add(1, Ordering::Relaxed);
        let guard = InflightGuard {
            inflight: Arc::clone(&worker.inflight),
            result_tx: worker.result_tx.clone(),
            id: 4242,
            completed: false,
        };

        drop(guard);

        assert_eq!(
            worker.inflight.load(Ordering::Relaxed),
            1,
            "queued cancellation owns the decrement until try_recv drains it"
        );
        let result = worker.try_recv().expect("cancellation result");
        assert_eq!(result.id, 4242);
        assert!(result.cancelled);
        assert_eq!(worker.inflight.load(Ordering::Relaxed), 0);
        assert!(worker.try_recv().is_none());
    }

    #[test]
    fn completed_job_leaves_inflight_for_result_drain() {
        let inflight = Arc::new(AtomicUsize::new(1));
        let (result_tx, _result_rx) = channel::<RenderResult>();
        let guard = InflightGuard {
            inflight: Arc::clone(&inflight),
            result_tx,
            id: 1,
            completed: false,
        };

        guard.mark_sent();
        assert_eq!(inflight.load(Ordering::Relaxed), 1);

        inflight.fetch_sub(1, Ordering::Relaxed);
        assert_eq!(inflight.load(Ordering::Relaxed), 0);
    }
}
