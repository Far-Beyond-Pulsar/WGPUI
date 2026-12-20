//! A debugging aid: stall the UI thread on purpose.
//!
//! `WGPUI_DEBUG_UI_STALL_MS=<stall>[:<every>]` blocks the UI thread for
//! `<stall>` milliseconds once every `<every>` milliseconds (default 500),
//! at the start of a window frame, the way a slow layout or a long editor
//! `render` would. It is the injected stall of the compositor gate
//! (`.agents/UI_COMPOSITOR_DESIGN.md`, 10.1): with it, a viewport whose frames
//! reach the screen through the UI thread shows a gap of `<stall>` ms, and one
//! that does not, does not. Measure with [`crate::present_timing`].
//!
//! Nothing is stalled unless it is set. [`set`] changes it at run time (a host
//! setting, a test app).

use std::cell::Cell;
use std::sync::LazyLock;

use parking_lot::Mutex;

use crate::time_ext::{Duration, Instant};

/// How long, and how often.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiStall {
    /// How long the UI thread is blocked.
    pub stall: Duration,
    /// How often.
    pub every: Duration,
}

impl UiStall {
    /// Parse `"<stall ms>[:<every ms>]"`. `None` for zero, empty or malformed.
    pub fn parse(text: &str) -> Option<Self> {
        let (stall, every) = match text.split_once(':') {
            Some((stall, every)) => (stall, Some(every)),
            None => (text, None),
        };
        let stall: u64 = stall.trim().parse().ok()?;
        let every: u64 = match every {
            Some(every) => every.trim().parse().ok()?,
            None => 500,
        };
        (stall > 0 && every > 0).then(|| Self {
            stall: Duration::from_millis(stall),
            every: Duration::from_millis(every),
        })
    }
}

static CONFIG: LazyLock<Mutex<Option<UiStall>>> = LazyLock::new(|| {
    Mutex::new(
        std::env::var("WGPUI_DEBUG_UI_STALL_MS")
            .ok()
            .and_then(|text| UiStall::parse(&text)),
    )
});

thread_local! {
    static LAST_STALL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Replace the stall (`None` stops it).
pub fn set(stall: Option<UiStall>) {
    *CONFIG.lock() = stall;
}

/// The stall in effect.
pub fn current() -> Option<UiStall> {
    *CONFIG.lock()
}

/// Called by the platform at the start of a window frame: sleeps if a stall
/// is configured and due. Returns whether it stalled.
pub(crate) fn maybe_stall() -> bool {
    let Some(config) = current() else {
        return false;
    };
    let now = Instant::now();
    let due = LAST_STALL.with(|last| match last.get() {
        Some(at) if now.duration_since(at) < config.every => false,
        _ => {
            last.set(Some(now));
            true
        }
    });
    if due {
        crate::render_stats::count("debug: injected UI stall");
        wgpui_scope!("wgpui: injected UI stall (WGPUI_DEBUG_UI_STALL_MS)");
        std::thread::sleep(config.stall);
    }
    due
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_settings_parse() {
        assert_eq!(
            UiStall::parse("50"),
            Some(UiStall {
                stall: Duration::from_millis(50),
                every: Duration::from_millis(500)
            })
        );
        assert_eq!(
            UiStall::parse("50:250"),
            Some(UiStall {
                stall: Duration::from_millis(50),
                every: Duration::from_millis(250)
            })
        );
        assert_eq!(UiStall::parse("0"), None);
        assert_eq!(UiStall::parse("x"), None);
        assert_eq!(UiStall::parse("50:0"), None);
    }
}
