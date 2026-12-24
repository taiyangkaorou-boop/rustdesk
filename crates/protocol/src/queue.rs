//! Bounded, low-latency media queues enforcing Drop-Oldest and IDR-protection policies.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use crate::ProtocolError;

/// Hard maximum capacity permitted for media pipeline queues (per latency red line).
pub const MAX_MEDIA_QUEUE_CAPACITY: usize = 3;

struct SlotState<T> {
    value: Option<T>,
    closed: bool,
    dropped: u64,
}

/// Thread-safe capacity-1 slot that always retains only the latest item (Drop-Oldest).
pub struct LatestSlot<T> {
    state: Mutex<SlotState<T>>,
    ready: Condvar,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    /// Creates an empty open slot.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(SlotState {
                value: None,
                closed: false,
                dropped: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// Replaces the stored item, returning the evicted older item if one was waiting.
    pub fn push(&self, item: T) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let evicted = guard.value.replace(item);
        if evicted.is_some() {
            guard.dropped = guard.dropped.saturating_add(1);
        }
        self.ready.notify_one();
        evicted
    }

    /// Takes the latest item immediately if available.
    #[must_use]
    pub fn try_take(&self) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.value.take()
    }

    /// Waits up to `timeout` for a new item, returning `None` on timeout or closure.
    #[must_use]
    pub fn wait_take(&self, timeout: Duration) -> Option<T> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.value.is_some() || guard.closed {
            let mut guard = guard;
            return guard.value.take();
        }
        let (mut guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |s| s.value.is_none() && !s.closed)
            .unwrap_or_else(PoisonError::into_inner);
        guard.value.take()
    }

    /// Marks the slot closed and wakes any waiting consumer thread.
    pub fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
        self.ready.notify_all();
    }

    /// Returns `true` if [`Self::close`] has been called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    /// Returns the total number of items evicted due to newer arrivals.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dropped
    }
}

/// Result returned when pushing an encoded frame into [`BoundedFrameQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome<T> {
    /// Item dropped due to queue pressure (if any).
    pub dropped: Option<T>,
    /// `true` when the drop broke inter-frame reference continuity and a PLI is recommended.
    pub needs_pli: bool,
}

struct QueuedFrame<T> {
    item: T,
    is_keyframe: bool,
}

/// Bounded queue (`1..=3`) for encoded video frames with IDR-preserving drop behavior.
///
/// Unlike raw textures, encoded P-frames depend on prior keyframes. When full, this queue
/// prefers evicting older non-keyframes and signals `needs_pli` whenever reference order breaks.
pub struct BoundedFrameQueue<T> {
    capacity: usize,
    items: VecDeque<QueuedFrame<T>>,
    dropped: u64,
}

impl<T> BoundedFrameQueue<T> {
    /// Creates a new bounded queue with capacity in `1..=MAX_MEDIA_QUEUE_CAPACITY`.
    ///
    /// # Errors
    /// Returns [`ProtocolError::InvalidHeader`] if `capacity` is `0` or greater than `3`.
    pub fn new(capacity: usize) -> Result<Self, ProtocolError> {
        if capacity == 0 || capacity > MAX_MEDIA_QUEUE_CAPACITY {
            return Err(ProtocolError::InvalidHeader {
                reason: "media queue capacity must be between 1 and 3",
            });
        }
        Ok(Self {
            capacity,
            items: VecDeque::with_capacity(capacity),
            dropped: 0,
        })
    }

    /// Pushes a frame while respecting the bounded capacity and IDR-preservation policy.
    pub fn push_frame(&mut self, item: T, is_keyframe: bool) -> PushOutcome<T> {
        if self.items.len() < self.capacity {
            self.items.push_back(QueuedFrame { item, is_keyframe });
            return PushOutcome {
                dropped: None,
                needs_pli: false,
            };
        }
        self.dropped = self.dropped.saturating_add(1);
        if is_keyframe {
            let dropped = self.items.pop_front().map(|entry| entry.item);
            self.items.push_back(QueuedFrame { item, is_keyframe });
            return PushOutcome {
                dropped,
                needs_pli: false,
            };
        }
        self.push_non_keyframe_when_full(item)
    }

    fn push_non_keyframe_when_full(&mut self, item: T) -> PushOutcome<T> {
        let Some(drop_idx) = self.items.iter().position(|entry| !entry.is_keyframe) else {
            return PushOutcome {
                dropped: Some(item),
                needs_pli: true,
            };
        };
        let dropped = self.items.remove(drop_idx).map(|entry| entry.item);
        self.items.push_back(QueuedFrame {
            item,
            is_keyframe: false,
        });
        PushOutcome {
            dropped,
            needs_pli: true,
        }
    }

    /// Pops the oldest queued frame in FIFO order.
    #[must_use]
    pub fn pop_front(&mut self) -> Option<T> {
        self.items.pop_front().map(|entry| entry.item)
    }

    /// Returns the number of currently queued frames.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Returns the configured maximum queue capacity.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns `true` when the queue holds no frames.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Returns the total number of dropped frames since creation.
    #[must_use]
    pub const fn dropped_count(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_slot_when_full_evicts_oldest_and_tracks_drops() {
        let slot = LatestSlot::new();
        assert_eq!(slot.push(1), None);
        assert_eq!(slot.push(2), Some(1));
        assert_eq!(slot.dropped_count(), 1);
        assert_eq!(slot.try_take(), Some(2));
        assert_eq!(slot.try_take(), None);
    }

    #[test]
    fn latest_slot_close_wakes_waiter_with_none() {
        let slot = LatestSlot::<u32>::new();
        slot.close();
        assert!(slot.is_closed());
        assert_eq!(slot.wait_take(Duration::from_millis(50)), None);
    }

    #[test]
    fn frame_queue_rejects_invalid_capacities() {
        assert!(BoundedFrameQueue::<u32>::new(0).is_err());
        assert!(BoundedFrameQueue::<u32>::new(MAX_MEDIA_QUEUE_CAPACITY + 1).is_err());
        assert!(BoundedFrameQueue::<u32>::new(2).is_ok());
    }

    #[test]
    fn frame_queue_when_full_preserves_keyframe_and_requests_pli() {
        let mut queue = BoundedFrameQueue::new(2).unwrap();
        assert!(!queue.push_frame("idr1", true).needs_pli);
        assert!(!queue.push_frame("p1", false).needs_pli);

        let outcome = queue.push_frame("p2", false);
        assert_eq!(outcome.dropped, Some("p1"));
        assert!(outcome.needs_pli);
        assert_eq!(queue.pop_front(), Some("idr1"));
        assert_eq!(queue.pop_front(), Some("p2"));

        let mut single = BoundedFrameQueue::new(1).unwrap();
        assert!(!single.push_frame("idr1", true).needs_pli);
        let dropped_p = single.push_frame("p1", false);
        assert_eq!(dropped_p.dropped, Some("p1"));
        assert!(dropped_p.needs_pli);
        assert_eq!(single.pop_front(), Some("idr1"));
    }
}
