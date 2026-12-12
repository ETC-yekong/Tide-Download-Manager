//! One contiguous byte range of a download.
//!
//! The split/steal algorithm needs bounds that can be shortened while a
//! connection is already streaming, so `end` and `cursor` are atomics shared by
//! the worker task and the coordinator. `end` is inclusive.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tide_ipc::SegmentView;

/// Sentinel for "the server never told us the length": read until EOF.
pub const UNKNOWN_END: u64 = u64::MAX;

pub struct Segment {
    pub index: u32,
    pub start: u64,
    pub end: AtomicU64,
    pub cursor: AtomicU64,
    /// Set when a stream of unknown length reaches EOF, because "cursor past
    /// end" cannot express completion when the end is unknowable.
    done: AtomicBool,
}

impl Segment {
    pub fn new(index: u32, start: u64, end: u64, cursor: u64) -> Arc<Self> {
        Arc::new(Self {
            index,
            start,
            end: AtomicU64::new(end),
            cursor: AtomicU64::new(cursor),
            done: AtomicBool::new(false),
        })
    }

    pub fn is_unknown(&self) -> bool {
        self.end.load(Ordering::Relaxed) == UNKNOWN_END
    }

    pub fn cursor(&self) -> u64 {
        self.cursor.load(Ordering::Relaxed)
    }

    pub fn mark_done(&self) {
        self.done.store(true, Ordering::Relaxed);
    }

    /// Bytes still to fetch. Unknown-length segments report `u64::MAX` so they
    /// are never steal candidates.
    pub fn remaining(&self) -> u64 {
        if self.done.load(Ordering::Relaxed) {
            return 0;
        }
        let end = self.end.load(Ordering::Relaxed);
        if end == UNKNOWN_END {
            return u64::MAX;
        }
        let cursor = self.cursor.load(Ordering::Relaxed);
        if cursor > end {
            0
        } else {
            end - cursor + 1
        }
    }

    pub fn is_done(&self) -> bool {
        if self.done.load(Ordering::Relaxed) {
            return true;
        }
        let end = self.end.load(Ordering::Relaxed);
        end != UNKNOWN_END && self.cursor.load(Ordering::Relaxed) > end
    }

    pub fn view(&self) -> SegmentView {
        let end = self.end.load(Ordering::Relaxed);
        SegmentView {
            index: self.index,
            start: self.start,
            // Report unknown-length segments as ending at 0; clients only use
            // this for display.
            end: if end == UNKNOWN_END { 0 } else { end },
            cursor: self.cursor.load(Ordering::Relaxed),
        }
    }
}

/// Split `[cursor, end]` in half, returning the upper half and shortening the
/// original. Callers must hold the segment-list lock.
///
/// Returns `None` when the range is too small to be worth splitting.
pub fn split_off(segment: &Arc<Segment>, min_segment: u64, new_index: u32) -> Option<Arc<Segment>> {
    let end = segment.end.load(Ordering::Relaxed);
    if end == UNKNOWN_END {
        return None;
    }
    let cursor = segment.cursor.load(Ordering::Relaxed);
    if cursor > end {
        return None;
    }
    let remaining = end - cursor + 1;
    if remaining < min_segment.saturating_mul(2) {
        return None;
    }
    let mid = cursor + remaining / 2;
    if mid <= cursor || mid > end {
        return None;
    }
    segment.end.store(mid - 1, Ordering::Relaxed);
    Some(Segment::new(new_index, mid, end, mid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_halves_the_range() {
        let seg = Segment::new(0, 0, 999, 0);
        let upper = split_off(&seg, 100, 1).expect("should split");
        assert_eq!(upper.start, 500);
        assert_eq!(upper.end.load(Ordering::Relaxed), 999);
        assert_eq!(seg.end.load(Ordering::Relaxed), 499);
        assert_eq!(seg.remaining(), 500);
        assert_eq!(upper.remaining(), 500);
    }

    #[test]
    fn refuses_tiny_ranges() {
        let seg = Segment::new(0, 0, 149, 0);
        assert!(split_off(&seg, 100, 1).is_none());
        assert_eq!(seg.end.load(Ordering::Relaxed), 149);
    }

    #[test]
    fn refuses_unknown_and_finished() {
        let seg = Segment::new(0, 0, UNKNOWN_END, 0);
        assert!(split_off(&seg, 1, 1).is_none());
        let seg = Segment::new(0, 0, 10, 11);
        assert!(split_off(&seg, 1, 1).is_none());
    }

    #[test]
    fn completion_is_cursor_past_end() {
        let seg = Segment::new(0, 10, 19, 10);
        assert!(!seg.is_done());
        seg.cursor.store(20, Ordering::Relaxed);
        assert!(seg.is_done());
        assert_eq!(seg.remaining(), 0);
    }
}
