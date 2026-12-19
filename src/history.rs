//! Fixed-capacity rolling history buffer backed by [`std::collections::VecDeque`].
//!
//! In Java you might reach for `ArrayDeque<Long>` and manually `pollFirst()` when
//! `size() == capacity`. Rust's `VecDeque<u64>` works the exact same way — a growable
//! ring buffer with O(1) push at the back and O(1) pop from the front.

use std::collections::VecDeque;

/// Fixed-capacity ring buffer of `u64` samples (used for TUI sparklines).
#[derive(Debug, Clone)]
pub struct RingHistory {
    samples: VecDeque<u64>,
    capacity: usize,
}

impl RingHistory {
    /// Creates an empty ring buffer that retains at most `capacity` samples.
    ///
    /// A capacity of `0` is clamped to `1` so the buffer can always store the latest reading.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Appends a new sample to the back, evicting the oldest sample if full.
    ///
    /// Notice `&mut self`: Rust makes mutation explicit in the method signature,
    /// unlike Java/TypeScript where any object reference can mutate internal state.
    pub fn push(&mut self, value: u64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    /// Returns a contiguous `Vec<u64>` (oldest -> newest) suitable for Ratatui's `Sparkline`.
    ///
    /// Why copy into a `Vec<u64>`? Because `VecDeque` wraps around an internal ring array,
    /// its elements live in *two* slices (`as_slices()`). Copying 60 `u64`s (480 bytes)
    /// once per frame is < 50 nanoseconds and keeps UI code simple.
    pub fn to_vec(&self) -> Vec<u64> {
        self.samples.iter().copied().collect()
    }

    /// Returns the most recently pushed value, if any.
    pub fn latest(&self) -> Option<u64> {
        self.samples.back().copied()
    }

    /// Number of samples currently stored.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Maximum number of samples retained.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns `true` when no samples have been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_history_evicts_oldest_when_full() {
        let mut hist = RingHistory::new(3);
        assert!(hist.is_empty());

        hist.push(10);
        hist.push(20);
        hist.push(30);
        assert_eq!(hist.len(), 3);
        assert_eq!(hist.to_vec(), vec![10, 20, 30]);

        // Pushing a 4th item evicts `10`.
        hist.push(40);
        assert_eq!(hist.len(), 3);
        assert_eq!(hist.to_vec(), vec![20, 30, 40]);
        assert_eq!(hist.latest(), Some(40));
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut hist = RingHistory::new(0);
        assert_eq!(hist.capacity(), 1);
        hist.push(55);
        hist.push(77);
        assert_eq!(hist.to_vec(), vec![77]);
    }
}
