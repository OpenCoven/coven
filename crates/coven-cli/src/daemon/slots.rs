//! A client can receive its response and reconnect before the old handler
//! finishes dropping its stream. Give that handler a short chance to return
//! its slot. Only the accept thread waits and it holds at most one socket.
use std::sync::{Condvar, Mutex};
use std::{sync::Arc, time::Duration};

const MAX_INFLIGHT: usize = 64;
// Stop can occupy all 64 handlers for hundreds of milliseconds. Allow
// one waiting socket per burst, checking for shutdown every 25 ms. Once
// the wait expires, reject overload immediately until a permit returns.
const HANDOFF: Duration = Duration::from_secs(1);
const SHUTDOWN_CHECK: Duration = Duration::from_millis(25);

#[derive(Default)]
struct Capacity {
    active: usize,
    saturated: bool,
}

#[derive(Default)]
pub(super) struct Slots {
    capacity: Mutex<Capacity>,
    released: Condvar,
}

impl Slots {
    pub(super) fn acquire(self: &Arc<Self>) -> Option<Permit> {
        self.acquire_for(HANDOFF, super::daemon_termination_requested)
    }

    fn acquire_for(
        self: &Arc<Self>,
        budget: Duration,
        stopping: impl Fn() -> bool,
    ) -> Option<Permit> {
        let mut capacity = self.capacity.lock().unwrap_or_else(|err| err.into_inner());
        if capacity.active >= MAX_INFLIGHT {
            let started = std::time::Instant::now();
            while capacity.active >= MAX_INFLIGHT {
                if capacity.saturated || stopping() {
                    return None;
                }
                let remaining = budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    capacity.saturated = true;
                    return None;
                }
                (capacity, _) = self
                    .released
                    .wait_timeout(capacity, remaining.min(SHUTDOWN_CHECK))
                    .unwrap_or_else(|err| err.into_inner());
            }
        }
        capacity.active += 1;
        Some(Permit(Arc::clone(self)))
    }
}

/// The closure owns the slot even if spawning its thread fails.
pub(super) struct Permit(Arc<Slots>);

impl Drop for Permit {
    fn drop(&mut self) {
        let mut capacity = self
            .0
            .capacity
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        capacity.active -= 1;
        capacity.saturated = false;
        drop(capacity);
        self.0.released.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturation_is_bounded_and_dropping_an_unstarted_handler_returns_its_slot() {
        let slots = Arc::new(Slots::default());
        let mut permits: Vec<_> = (0..MAX_INFLIGHT)
            .map(|_| slots.acquire().unwrap())
            .collect();
        assert!(slots.acquire_for(Duration::ZERO, || false).is_none());
        assert!(slots
            .acquire_for(HANDOFF, || panic!("already saturated"))
            .is_none());
        let permit = permits.pop().unwrap();
        let handler = move || drop(permit);
        drop(handler);
        let _replacement = slots.acquire_for(Duration::ZERO, || false).unwrap();
        assert!(slots.acquire_for(Duration::ZERO, || false).is_none());
    }

    #[test]
    fn a_waiter_can_take_the_slot_of_an_unwinding_handler() {
        let slots = Arc::new(Slots::default());
        let mut permits: Vec<_> = (0..MAX_INFLIGHT)
            .map(|_| slots.acquire().unwrap())
            .collect();
        let permit = permits.pop().unwrap();
        let (ready, waiting) = std::sync::mpsc::channel();
        let other = Arc::clone(&slots);
        let waiter = std::thread::spawn(move || {
            // The predicate runs while holding the mutex. The handler
            // cannot return capacity before the waiter releases it.
            other.acquire_for(Duration::from_secs(5), || {
                let _ = ready.send(());
                false
            })
        });
        waiting.recv().unwrap();
        assert!(std::panic::catch_unwind(move || {
            let _permit = permit;
            panic!("failed handler");
        })
        .is_err());
        let _replacement = waiter.join().unwrap().unwrap();
        assert!(slots.acquire_for(Duration::ZERO, || false).is_none());
    }

    #[test]
    fn shutdown_interrupts_a_full_listener_without_marking_it_saturated() {
        let slots = Arc::new(Slots::default());
        let _permits: Vec<_> = (0..MAX_INFLIGHT)
            .map(|_| slots.acquire().unwrap())
            .collect();
        let polls = std::cell::Cell::new(0);
        assert!(slots
            .acquire_for(HANDOFF, || {
                polls.set(polls.get() + 1);
                polls.get() == 2
            })
            .is_none());
        assert_eq!(polls.get(), 2);
        assert!(!slots.capacity.lock().unwrap().saturated);
    }
}
