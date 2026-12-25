//! Bounded thread-safe receive queues and atomic counters backing [`crate::QuicTransport`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use crate::{TransportError, TransportStats};

#[derive(Default)]
pub(crate) struct AtomicStats {
    pub(crate) media_sent: AtomicU64,
    pub(crate) media_received: AtomicU64,
    pub(crate) control_sent: AtomicU64,
    pub(crate) control_received: AtomicU64,
}

impl AtomicStats {
    pub(crate) fn snapshot(&self, conn: &quinn::Connection) -> TransportStats {
        let rtt_us = u32::try_from(conn.rtt().as_micros()).unwrap_or(u32::MAX);
        TransportStats {
            rtt_us,
            media_sent: self.media_sent.load(Ordering::Relaxed),
            media_received: self.media_received.load(Ordering::Relaxed),
            control_sent: self.control_sent.load(Ordering::Relaxed),
            control_received: self.control_received.load(Ordering::Relaxed),
        }
    }
}

struct BoundedQueueState<T> {
    items: VecDeque<T>,
    closed: bool,
}

pub(crate) enum PushOutcome<T> {
    Enqueued,
    Full(T),
    Closed,
}

pub(crate) struct BoundedRxQueue<T> {
    capacity: usize,
    drop_oldest: bool,
    state: Mutex<BoundedQueueState<T>>,
    ready: Condvar,
}

impl<T> BoundedRxQueue<T> {
    pub(crate) fn new(capacity: usize, drop_oldest: bool) -> Self {
        Self {
            capacity,
            drop_oldest,
            state: Mutex::new(BoundedQueueState {
                items: VecDeque::with_capacity(capacity),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, item: T) -> PushOutcome<T> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.closed {
            return PushOutcome::Closed;
        }
        if guard.items.len() >= self.capacity {
            if self.drop_oldest {
                let _ = guard.items.pop_front();
            } else {
                return PushOutcome::Full(item);
            }
        }
        guard.items.push_back(item);
        self.ready.notify_one();
        PushOutcome::Enqueued
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    pub(crate) fn try_pop(&self) -> Result<Option<T>, TransportError> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(item) = guard.items.pop_front() {
            return Ok(Some(item));
        }
        if guard.closed {
            return Err(TransportError::ConnectionClosed);
        }
        Ok(None)
    }

    pub(crate) fn pop_timeout(&self, timeout: Duration) -> Result<Option<T>, TransportError> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |s| s.items.is_empty() && !s.closed)
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(item) = guard.items.pop_front() {
            return Ok(Some(item));
        }
        if guard.closed {
            return Err(TransportError::ConnectionClosed);
        }
        Ok(None)
    }

    pub(crate) fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
        self.ready.notify_all();
    }
}
