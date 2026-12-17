//! Tight document reconciliation.
//!
//! A foreground queue apply may own its mutation. Other reconciliation for
//! that same document retries when the holder releases, on a short loop.
//! A degraded controller probe keeps its own long backoff. A real operator-text
//! or concurrent-exchange conflict stays fail-closed and is not retried here.
//!
//! [`ReconcileSlot`] runs one reconcile body at a time. A second caller waits
//! for that body and takes its result. It does not start another reconcile,
//! and the wait is not a controller-response timeout.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Scheduled retry after a deferred reconcile. Replaces the 30s self-heal park.
pub const RECONCILE_TIGHT_RETRY: Duration = Duration::from_millis(100);

/// Poll while a fresh live apply holder still owns the document.
pub const RECONCILE_HOLDER_POLL: Duration = Duration::from_millis(50);

/// How long the idle watch sleeps when a tight retry is already due, so the
/// loop yields without waiting out the normal poll.
const RECONCILE_DUE_YIELD: Duration = Duration::from_millis(1);

/// When a deferred self-heal should run again, and whether that deadline
/// pulls a document-wide quiet window back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfHealDeferTiming {
    pub delay: Duration,
    pub due: Instant,
    pub not_before: Instant,
    /// Set when `delay` is the tight retry. The idle poll sleeps until this
    /// instant instead of the normal poll interval. `None` leaves that poll
    /// alone (degraded-controller backoff and operator-typing quiet).
    pub retry_at: Option<Instant>,
}

/// Holder contention, a route-owned lifecycle still awaiting delivery, and a
/// controller-response timeout are the same document still reconciling.
/// Operator-text and concurrent-exchange conflicts are not.
pub fn is_tight_reconcile_retry(error: &str) -> bool {
    if is_fail_closed_reconcile_conflict(error) {
        return false;
    }
    error.contains("queue mutation deferred")
        || error.contains("awaiting authority delivery")
        || error.contains("route-owned queue lifecycle remains in progress")
        || error.contains("waiting for project controller response")
}

fn is_fail_closed_reconcile_conflict(error: &str) -> bool {
    error.contains("retained_transition_refused_operator_text_loss")
        || error.contains("operator text")
        || error.contains("concurrent exchange")
        || error.contains("'exchange' changed")
}

/// `degraded` is the backoff for a controller that is actually degraded.
/// A tight error retries at [`RECONCILE_TIGHT_RETRY`] and may move `not_before`
/// earlier so an unrelated typing quiet does not cover the holder.
pub fn self_heal_defer_timing(
    now: Instant,
    not_before: Instant,
    error: &str,
    degraded: Duration,
) -> SelfHealDeferTiming {
    if is_tight_reconcile_retry(error) {
        let delay = RECONCILE_TIGHT_RETRY;
        let due = now + delay;
        SelfHealDeferTiming {
            delay,
            due,
            not_before: not_before.min(due),
            retry_at: Some(due),
        }
    } else {
        SelfHealDeferTiming {
            delay: degraded,
            due: now + degraded,
            not_before,
            retry_at: None,
        }
    }
}

/// Idle-watch sleep. `poll` is the normal interval. A scheduled tight retry
/// wakes at `retry_at` instead of waiting out `poll`.
pub fn reconcile_poll_delay(now: Instant, retry_at: Option<Instant>, poll: Duration) -> Duration {
    let Some(retry_at) = retry_at else {
        return poll;
    };
    if now >= retry_at {
        return RECONCILE_DUE_YIELD;
    }
    poll.min(retry_at.saturating_duration_since(now))
}

struct ReconcileSlotState<T> {
    running: bool,
    waiters: usize,
    result: Option<Result<T, String>>,
}

/// One in-flight reconcile. The lead runs `body` once. Waiters block until
/// that body finishes and clone its result. A lead panic leaves no result, so
/// a waiter may become the next lead. Re-entering the same slot on the lead
/// thread runs `body` directly, so the lead cannot deadlock on itself.
pub struct ReconcileSlot<T> {
    state: Mutex<ReconcileSlotState<T>>,
    wake: Condvar,
}

thread_local! {
    static LEAD_SLOTS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct LeadGuard {
    addr: usize,
}

impl Drop for LeadGuard {
    fn drop(&mut self) {
        LEAD_SLOTS.with(|slots| {
            let mut slots = slots.borrow_mut();
            if let Some(index) = slots.iter().rposition(|addr| *addr == self.addr) {
                slots.swap_remove(index);
            }
        });
    }
}

impl<T: Clone> ReconcileSlot<T> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ReconcileSlotState {
                running: false,
                waiters: 0,
                result: None,
            }),
            wake: Condvar::new(),
        })
    }

    fn addr(&self) -> usize {
        self as *const Self as usize
    }

    fn is_reentering(&self) -> bool {
        let addr = self.addr();
        LEAD_SLOTS.with(|slots| slots.borrow().contains(&addr))
    }

    fn enter_lead(&self) -> LeadGuard {
        let addr = self.addr();
        LEAD_SLOTS.with(|slots| slots.borrow_mut().push(addr));
        LeadGuard { addr }
    }

    pub fn run_or_join(&self, body: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        if self.is_reentering() {
            return body();
        }
        loop {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.running {
                state.waiters += 1;
                while state.running {
                    state = self
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poison| poison.into_inner());
                }
                state.waiters -= 1;
                if let Some(result) = state.result.clone() {
                    return result;
                }
                // The lead panicked and left no result. Become the next lead
                // when no other waiter already has.
                if state.running {
                    continue;
                }
            }
            state.running = true;
            state.result = None;
            drop(state);
            break;
        }

        let _lead = self.enter_lead();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        drop(_lead);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match outcome {
            Ok(result) => {
                state.result = Some(result.clone());
                state.running = false;
                self.wake.notify_all();
                result
            }
            Err(payload) => {
                state.result = None;
                state.running = false;
                self.wake.notify_all();
                drop(state);
                std::panic::resume_unwind(payload);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn holder_deferral_retries_at_100ms_and_a_conflict_keeps_the_degraded_backoff() {
        let now = Instant::now();
        let quiet = now + Duration::from_secs(2);
        let degraded = Duration::from_secs(30);
        let deferred = "queue mutation deferred: another owner is applying maintenance for plan.md (holder: a foreground queue apply (closeout, write, queue, or repair), pid 2791506, last heartbeat 1s ago); retry after it completes";
        let timing = self_heal_defer_timing(now, quiet, deferred, degraded);
        assert_eq!(timing.delay, RECONCILE_TIGHT_RETRY);
        assert_eq!(timing.delay, Duration::from_millis(100));
        assert_ne!(timing.delay, degraded);
        assert_eq!(timing.not_before, now + RECONCILE_TIGHT_RETRY);
        assert_eq!(timing.retry_at, Some(now + RECONCILE_TIGHT_RETRY));

        for error in [
            "route-owned queue lifecycle remains in progress: retained projection gen-1 (write) is awaiting authority delivery",
            "timed out after 5.0s waiting for project controller response",
        ] {
            let timing = self_heal_defer_timing(now, quiet, error, degraded);
            assert_eq!(timing.delay, Duration::from_millis(100), "{error}");
            assert_eq!(timing.retry_at, Some(now + Duration::from_millis(100)));
        }

        for error in [
            "retained_transition_refused_operator_text_loss",
            "operator text would be overwritten",
            "a concurrent exchange edit must remain a real compact conflict",
            "section 'exchange' changed under the agent",
            "queue mutation deferred while operator text was still being composed",
            "injected maintenance failure",
            "queue projection self-heal worker disconnected",
        ] {
            let timing = self_heal_defer_timing(now, quiet, error, degraded);
            assert_eq!(timing.delay, degraded, "{error}");
            assert_eq!(timing.not_before, quiet, "{error}");
            assert!(timing.retry_at.is_none(), "{error}");
        }
    }

    #[test]
    fn the_poll_wakes_for_a_tight_retry_and_otherwise_keeps_its_interval() {
        let now = Instant::now();
        let poll = Duration::from_millis(500);
        assert_eq!(reconcile_poll_delay(now, None, poll), poll);
        assert_eq!(
            reconcile_poll_delay(now, Some(now + Duration::from_millis(40)), poll),
            Duration::from_millis(40)
        );
        assert_eq!(
            reconcile_poll_delay(now, Some(now + Duration::from_secs(2)), poll),
            poll
        );
        assert_eq!(
            reconcile_poll_delay(now, Some(now), poll),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn a_second_reconcile_joins_the_in_flight_run_and_the_waiter_proceeds_when_it_finishes() {
        let slot = ReconcileSlot::<u32>::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let lead_inside = Arc::new(Barrier::new(2));
        let release_lead = Arc::new(Barrier::new(2));

        let lead_slot = Arc::clone(&slot);
        let lead_runs = Arc::clone(&runs);
        let lead_inside_lead = Arc::clone(&lead_inside);
        let release_lead_lead = Arc::clone(&release_lead);
        let lead = thread::spawn(move || {
            lead_slot.run_or_join(|| {
                lead_runs.fetch_add(1, Ordering::SeqCst);
                lead_inside_lead.wait();
                release_lead_lead.wait();
                Ok(7)
            })
        });

        lead_inside.wait();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the lead has started");

        let waiter_slot = Arc::clone(&slot);
        let waiter_runs = Arc::clone(&runs);
        let waiter = thread::spawn(move || {
            let started = Instant::now();
            let result = waiter_slot.run_or_join(|| {
                waiter_runs.fetch_add(1, Ordering::SeqCst);
                Ok(9)
            });
            (result, started.elapsed())
        });

        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "a second reconcile must not start while one is in flight"
        );
        release_lead.wait();

        let (result, elapsed) = waiter.join().unwrap();
        assert_eq!(result, Ok(7));
        assert_eq!(lead.join().unwrap(), Ok(7));
        assert!(
            elapsed < Duration::from_secs(5),
            "the waiter must not give up on a controller-response timeout, elapsed {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(30), "elapsed {elapsed:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let again = slot.run_or_join(|| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(3)
        });
        assert_eq!(again, Ok(3));
        assert_eq!(
            runs.load(Ordering::SeqCst),
            2,
            "a later reconcile runs once the in-flight one has finished"
        );
    }

    #[test]
    fn a_panicking_lead_lets_a_waiter_become_the_next_reconcile() {
        let slot = ReconcileSlot::<u32>::new();
        let entered = Arc::new(Barrier::new(2));
        let lead_slot = Arc::clone(&slot);
        let entered_lead = Arc::clone(&entered);
        let lead = thread::spawn(move || {
            lead_slot.run_or_join(|| -> Result<u32, String> {
                entered_lead.wait();
                panic!("lead failed");
            })
        });
        entered.wait();
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_waiter = Arc::clone(&runs);
        let result = slot.run_or_join(|| {
            runs_waiter.fetch_add(1, Ordering::SeqCst);
            Ok(4)
        });
        assert_eq!(result, Ok(4));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(lead.join().is_err(), "the lead panic still propagates");
    }
}
