//! Present timestamps: when each window present happened, how long the
//! present call took and how many new external-surface frames (the 3D
//! viewport) it put on screen.
//!
//! This is the measurement behind the compositor gate
//! (`.agents/UI_COMPOSITOR_DESIGN.md`, 10.1): with the UI thread stalled on
//! purpose ([`crate::debug_ui_stall`]), the spacing of presents that showed a
//! new surface frame must not change.
//!
//! Off by default: then recording is one relaxed atomic load per present. Turn
//! it on with `WGPUI_PRESENT_TIMING=1` or [`set_enabled`]. The record is a
//! ring of the last [`CAPACITY`] presents across all windows, so it never
//! grows.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use parking_lot::Mutex;

use crate::time_ext::{Duration, Instant};

/// Presents kept; older ones are overwritten.
pub const CAPACITY: usize = 16 * 1024;

static ENABLED: LazyLock<AtomicBool> = LazyLock::new(|| {
    AtomicBool::new(
        std::env::var("WGPUI_PRESENT_TIMING").is_ok_and(|value| value != "0" && !value.is_empty()),
    )
});

#[derive(Clone, Copy)]
struct Entry {
    at: Instant,
    present_call: Duration,
    surface_frames: u32,
}

struct Ring {
    entries: Vec<Entry>,
    next: usize,
}

static RING: Mutex<Ring> = Mutex::new(Ring {
    entries: Vec::new(),
    next: 0,
});

/// Start or stop recording. Stopping keeps what was recorded.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether presents are being recorded.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Forget every recorded present.
pub fn reset() {
    let mut ring = RING.lock();
    ring.entries.clear();
    ring.next = 0;
}

/// Record one present. `surface_frames` is how many external surfaces showed
/// a frame they had not shown before.
pub(crate) fn record(present_call: Duration, surface_frames: u32) {
    if !enabled() {
        return;
    }
    let entry = Entry {
        at: Instant::now(),
        present_call,
        surface_frames,
    };
    let mut ring = RING.lock();
    if ring.entries.len() < CAPACITY {
        ring.entries.push(entry);
    } else {
        let next = ring.next;
        ring.entries[next] = entry;
    }
    ring.next = (ring.next + 1) % CAPACITY;
}

/// Order statistics of a set of durations, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Percentiles {
    /// How many values.
    pub count: usize,
    /// Median.
    pub p50: f64,
    /// 95th percentile.
    pub p95: f64,
    /// 99th percentile.
    pub p99: f64,
    /// Largest.
    pub max: f64,
}

impl Percentiles {
    /// From durations in milliseconds, in any order.
    pub fn of(mut values: Vec<f64>) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_by(|a, b| a.total_cmp(b));
        let at = |fraction: f64| {
            let index = ((values.len() - 1) as f64 * fraction).round() as usize;
            values[index]
        };
        Self {
            count: values.len(),
            p50: at(0.50),
            p95: at(0.95),
            p99: at(0.99),
            max: *values.last().unwrap(),
        }
    }
}

impl std::fmt::Display for Percentiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "n={} p50={:.2} p95={:.2} p99={:.2} max={:.2} ms",
            self.count, self.p50, self.p95, self.p99, self.max
        )
    }
}

/// What the record holds, summarised.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    /// Time between consecutive presents of any kind.
    pub present_interval: Percentiles,
    /// Time between consecutive presents that showed a new surface frame: the
    /// viewport's spacing on screen.
    pub surface_interval: Percentiles,
    /// How long the present call itself took (submit lock held).
    pub present_call: Percentiles,
}

/// Summarise the recorded presents (oldest first; all windows together).
pub fn summary() -> Summary {
    let entries = {
        let ring = RING.lock();
        let mut entries = Vec::with_capacity(ring.entries.len());
        if ring.entries.len() == CAPACITY {
            entries.extend_from_slice(&ring.entries[ring.next..]);
            entries.extend_from_slice(&ring.entries[..ring.next]);
        } else {
            entries.extend_from_slice(&ring.entries);
        }
        entries
    };
    let millis = |duration: Duration| duration.as_secs_f64() * 1000.0;
    let intervals = |entries: &mut dyn Iterator<Item = &Entry>| {
        let mut previous: Option<Instant> = None;
        let mut values = Vec::new();
        for entry in entries {
            if let Some(previous) = previous {
                values.push(millis(entry.at.duration_since(previous)));
            }
            previous = Some(entry.at);
        }
        Percentiles::of(values)
    };
    Summary {
        present_interval: intervals(&mut entries.iter()),
        surface_interval: intervals(&mut entries.iter().filter(|entry| entry.surface_frames > 0)),
        present_call: Percentiles::of(entries.iter().map(|entry| millis(entry.present_call)).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_pick_ranked_values() {
        let p = Percentiles::of((1..=100).map(f64::from).collect());
        assert_eq!(p.count, 100);
        assert_eq!(p.p50, 51.0);
        assert_eq!(p.p95, 95.0);
        assert_eq!(p.max, 100.0);
        assert_eq!(Percentiles::of(Vec::new()), Percentiles::default());
    }
}
