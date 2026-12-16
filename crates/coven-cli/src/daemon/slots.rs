//! A client can receive its response and reconnect before the old handler
//! finishes dropping its stream. Give that handler a short chance to return
//! its slot. Only the accept thread waits and it holds at most one socket.
use std::sync::{Condvar, Mutex};
use std::{sync::Arc, time::Duration};

const MAX_INFLIGHT: usize = 64;
const HANDOFF: Duration = Duration::from_millis(25);

#[derive(Default)]
pub(super) struct Slots {
    active: Mutex<usize>,
    released: Condvar,
}

impl Slots {
    pub(super) fn acquire(self: &Arc<Self>) -> Option<Permit> {
        self.acquire_for(HANDOFF)
    }

    fn acquire_for(self: &Arc<Self>, budget: Duration) -> Option<Permit> {
        let active = self.active.lock().unwrap_or_else(|err| err.into_inner());
        let (mut active, _) = self
            .released
            .wait_timeout_while(active, budget, |n| *n >= MAX_INFLIGHT)
            .unwrap_or_else(|err| err.into_inner());
        if *active >= MAX_INFLIGHT {
            return None;
        }
        *active += 1;
        Some(Permit(Arc::clone(self)))
    }
}

/// The closure owns the slot even if spawning its thread fails.
pub(super) struct Permit(Arc<Slots>);

impl Drop for Permit {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap_or_else(|err| err.into_inner()) -= 1;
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
        assert!(slots.acquire_for(Duration::ZERO).is_none());
        let permit = permits.pop().unwrap();
        let handler = move || drop(permit);
        drop(handler);
        let _replacement = slots.acquire_for(Duration::ZERO).unwrap();
        assert!(slots.acquire_for(Duration::ZERO).is_none());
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
            // Signal under the mutex so the drop cannot precede the wait.
            let guard = other.active.lock().unwrap();
            assert_eq!(*guard, MAX_INFLIGHT);
            ready.send(()).unwrap();
            let (guard, timeout) = other
                .released
                .wait_timeout_while(guard, Duration::from_secs(5), |n| *n >= MAX_INFLIGHT)
                .unwrap();
            assert!(!timeout.timed_out());
            assert_eq!(*guard, MAX_INFLIGHT - 1);
        });
        waiting.recv().unwrap();
        assert!(std::panic::catch_unwind(move || {
            let _permit = permit;
            panic!("failed handler");
        })
        .is_err());
        waiter.join().unwrap();
        let _replacement = slots.acquire_for(Duration::ZERO).unwrap();
        assert!(slots.acquire_for(Duration::ZERO).is_none());
    }
}
