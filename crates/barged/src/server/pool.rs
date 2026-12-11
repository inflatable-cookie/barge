//! The bounded queue between the accept loop and the request workers.
//!
//! A connection waits here until a worker is free and its source address is
//! under its share of workers, so a source that holds idle sockets open delays
//! only itself.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Condvar, Mutex, PoisonError};

use super::lock;

/// Threads reading requests and answering the short ones.
pub(super) const WORKERS: usize = 16;

/// What one source, and all of them together, may occupy.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub(super) active_per_source: usize,
    pub(super) waiting_per_source: usize,
    pub(super) waiting: usize,
}

pub(super) const LIMITS: Limits = Limits {
    active_per_source: 4,
    waiting_per_source: 32,
    waiting: 128,
};

/// A peer's address; `None` is the local control socket.
pub(super) type Source = Option<IpAddr>;

struct State<T> {
    waiting: VecDeque<(Source, T)>,
    active: HashMap<Source, usize>,
    closed: bool,
}

pub(super) struct ConnectionQueue<T> {
    limits: Limits,
    state: Mutex<State<T>>,
    ready: Condvar,
}

/// A source's hold on one worker, given back on drop.
pub(super) struct Claim<'a, T> {
    queue: &'a ConnectionQueue<T>,
    source: Source,
}

/// Closes its queue on drop, so workers stop however the accept loop ends.
pub(super) struct Closer<'a, T>(&'a ConnectionQueue<T>);

impl<T> ConnectionQueue<T> {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            state: Mutex::new(State {
                waiting: VecDeque::new(),
                active: HashMap::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Queue `item`, or hand it back when its source or the queue is full.
    pub(super) fn push(&self, source: Source, item: T) -> std::result::Result<(), T> {
        let mut state = lock(&self.state);
        let from_source = state
            .waiting
            .iter()
            .filter(|(other, _)| *other == source)
            .count();
        if state.waiting.len() >= self.limits.waiting
            || from_source >= self.limits.waiting_per_source
        {
            return Err(item);
        }
        state.waiting.push_back((source, item));
        self.ready.notify_one();
        Ok(())
    }

    /// The oldest item whose source may take another worker, blocking until
    /// there is one. `None` once the queue is closed.
    pub(super) fn pop(&self) -> Option<(T, Claim<'_, T>)> {
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return None;
            }
            if let Some(claimed) = self.take(&mut state) {
                return Some(claimed);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn take(&self, state: &mut State<T>) -> Option<(T, Claim<'_, T>)> {
        let index = state.waiting.iter().position(|(source, _)| {
            state.active.get(source).copied().unwrap_or(0) < self.limits.active_per_source
        })?;
        let (source, item) = state.waiting.remove(index)?;
        *state.active.entry(source).or_default() += 1;
        Some((
            item,
            Claim {
                queue: self,
                source,
            },
        ))
    }

    pub(super) fn closer(&self) -> Closer<'_, T> {
        Closer(self)
    }
}

impl<T> Drop for Closer<'_, T> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.closed = true;
        state.waiting.clear();
        self.0.ready.notify_all();
    }
}

impl<T> Drop for Claim<'_, T> {
    fn drop(&mut self) {
        let mut state = lock(&self.queue.state);
        if let Some(count) = state.active.get_mut(&self.source) {
            *count -= 1;
            if *count == 0 {
                state.active.remove(&self.source);
            }
        }
        self.queue.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Limits = Limits {
        active_per_source: 1,
        waiting_per_source: 2,
        waiting: 3,
    };

    #[test]
    fn a_source_at_its_share_does_not_hold_back_another() {
        let queue = ConnectionQueue::new(SMALL);
        let noisy = Some(IpAddr::from([192, 0, 2, 1]));
        let quiet = Some(IpAddr::from([192, 0, 2, 2]));
        queue.push(noisy, "first").unwrap();
        queue.push(noisy, "second").unwrap();
        let (item, claim) = queue.pop().unwrap();
        assert_eq!(item, "first");
        queue.push(quiet, "other").unwrap();
        // "second" is older, but its source already holds a worker.
        assert_eq!(queue.pop().unwrap().0, "other");
        drop(claim);
        assert_eq!(queue.pop().unwrap().0, "second");
    }

    #[test]
    fn waiting_connections_are_bounded_per_source_and_in_all() {
        let queue = ConnectionQueue::new(SMALL);
        let noisy = Some(IpAddr::from([192, 0, 2, 1]));
        queue.push(noisy, 1).unwrap();
        queue.push(noisy, 2).unwrap();
        assert_eq!(queue.push(noisy, 3), Err(3));
        queue.push(None, 4).unwrap();
        assert_eq!(queue.push(Some(IpAddr::from([192, 0, 2, 3])), 5), Err(5));
        drop(queue.closer());
        assert!(queue.pop().is_none());
    }
}
