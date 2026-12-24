//! Whether a window's swapchain can be used, and when to try it again.
//!
//! Configuring a swapchain waits for the GPU to go idle and fails when it is
//! busy (restoring a minimized window during a long frame). That is not an
//! error to stop on: the window keeps its last picture and tries again on a
//! later frame, backing off so a busy GPU is not spun on, with a bounded log.
//! A lost device is not tracked here: its callback reports it and the
//! platform replaces the renderer.

use std::time::Duration;

use crate::time_ext::Instant;

/// The wait before the first retry; each further failure doubles it.
const FIRST_DELAY: Duration = Duration::from_millis(16);
/// The longest wait between retries.
const MAX_DELAY: Duration = Duration::from_millis(250);
/// The least time between two log lines about one run of failures.
const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// A run of failures since the last image was acquired.
#[derive(Clone, Copy)]
struct Failing {
    since: Instant,
    attempts: u32,
    retry_at: Instant,
    logged_at: Instant,
}

/// What a run of failures has come to, for the log.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) attempts: u32,
    pub(crate) lasted: Duration,
}

#[derive(Default)]
pub(crate) struct SurfaceHealth {
    /// The swapchain does not have the current configuration: no image may be
    /// acquired from it until configuring succeeds. wgpu reports acquired
    /// images with the size last *asked* for, also when that failed, so
    /// nothing downstream can tell a stale swapchain from a good one.
    needs_configure: bool,
    failing: Option<Failing>,
    occluded_until: Option<Instant>,
}

impl SurfaceHealth {
    pub(crate) fn needs_configure(&self) -> bool {
        self.needs_configure
    }

    /// The configuration changed, or the swapchain is new.
    pub(crate) fn require_configure(&mut self) {
        self.needs_configure = true;
    }

    pub(crate) fn configured(&mut self) {
        self.needs_configure = false;
    }

    /// Whether the swapchain may be tried at `now`.
    pub(crate) fn due(&self, now: Instant) -> bool {
        self.failing.is_none_or(|failing| now >= failing.retry_at)
    }

    // The threaded compositor parks unpresented packets itself. Only the
    // inline driver needs to withhold frame credit while the window is hidden.
    pub(crate) fn inline_frame_due(&self, now: Instant) -> bool {
        self.due(now) && self.occluded_until.is_none_or(|until| now >= until)
    }

    pub(crate) fn occluded_until(&self) -> Option<Instant> {
        self.occluded_until
    }

    pub(crate) fn occluded(&mut self, now: Instant) {
        // Some platforms never send a reveal event, so still probe periodically.
        self.occluded_until = Some(now + Duration::from_millis(100));
    }

    pub(crate) fn revealed(&mut self) -> bool {
        self.occluded_until.take().is_some()
    }

    /// Something failed at `now`: wait before trying again. Returns the run
    /// so far when it is time to log it (the first failure, then once per
    /// [`LOG_INTERVAL`]).
    pub(crate) fn failed(&mut self, now: Instant) -> Option<Run> {
        let first = self.failing.is_none();
        let failing = self.failing.get_or_insert(Failing {
            since: now,
            attempts: 0,
            retry_at: now,
            logged_at: now,
        });
        failing.attempts = failing.attempts.saturating_add(1);
        let doublings = (failing.attempts - 1).min(8);
        failing.retry_at = now + (FIRST_DELAY * (1 << doublings)).min(MAX_DELAY);
        if !first && now.duration_since(failing.logged_at) < LOG_INTERVAL {
            return None;
        }
        failing.logged_at = now;
        Some(Run {
            attempts: failing.attempts,
            lasted: now.duration_since(failing.since),
        })
    }

    /// An image was acquired. Returns the run this ended, if any.
    pub(crate) fn succeeded(&mut self, now: Instant) -> Option<Run> {
        self.occluded_until = None;
        self.failing.take().map(|failing| Run {
            attempts: failing.attempts,
            lasted: now.duration_since(failing.since),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occlusion_defers_only_inline_frames_until_reveal_or_retry() {
        let mut health = SurfaceHealth::default();
        let now = Instant::now();
        health.occluded(now);
        assert!(health.due(now));
        assert_eq!(
            health.occluded_until(),
            Some(now + Duration::from_millis(100))
        );
        assert!(!health.inline_frame_due(now + Duration::from_millis(99)));
        assert!(health.inline_frame_due(now + Duration::from_millis(100)));
        assert!(health.revealed());
        assert!(health.inline_frame_due(now));
        assert!(!health.revealed());

        health.occluded(now);
        assert!(health.succeeded(now + Duration::from_millis(100)).is_none());
        assert!(health.occluded_until().is_none());

        health.occluded(now);
        health.failed(now);
        assert!(health.revealed());
        assert!(!health.inline_frame_due(now));
        assert!(health.inline_frame_due(now + FIRST_DELAY));
    }

    #[test]
    fn a_new_configuration_blocks_acquiring_until_it_succeeds() {
        let mut health = SurfaceHealth::default();
        assert!(!health.needs_configure());
        health.require_configure();
        let start = Instant::now();
        health.failed(start);
        assert!(health.needs_configure(), "a failed configure stays owed");
        health.configured();
        assert!(!health.needs_configure());
    }

    #[test]
    fn a_failure_is_retried_later_and_backs_off_up_to_a_limit() {
        let mut health = SurfaceHealth::default();
        let mut now = Instant::now();
        assert!(health.due(now));
        let mut waits = Vec::new();
        for _ in 0..40 {
            health.failed(now);
            assert!(!health.due(now), "never retried in the same instant");
            let mut wait = Duration::ZERO;
            while !health.due(now + wait) {
                wait += Duration::from_millis(1);
            }
            waits.push(wait);
            now += wait;
        }
        assert_eq!(waits[0], FIRST_DELAY);
        assert_eq!(waits[1], FIRST_DELAY * 2);
        assert!(waits.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(waits[39], MAX_DELAY);
    }

    #[test]
    fn a_long_run_of_failures_logs_a_bounded_number_of_lines() {
        let mut health = SurfaceHealth::default();
        let start = Instant::now();
        let mut lines = 0;
        // A minute of failing every 16 ms.
        for step in 0..3750u32 {
            if health
                .failed(start + Duration::from_millis(16) * step)
                .is_some()
            {
                lines += 1;
            }
        }
        assert!((2..=13).contains(&lines), "{lines} lines");
    }

    #[test]
    fn success_ends_the_run_and_the_next_one_starts_over() {
        let mut health = SurfaceHealth::default();
        let start = Instant::now();
        assert_eq!(health.succeeded(start), None);
        health.failed(start);
        health.failed(start + FIRST_DELAY);
        let later = start + Duration::from_secs(1);
        assert_eq!(
            health.succeeded(later),
            Some(Run {
                attempts: 2,
                lasted: Duration::from_secs(1),
            })
        );
        assert!(health.due(later));
        assert!(health.failed(later).is_some(), "a new run logs at once");
    }
}
