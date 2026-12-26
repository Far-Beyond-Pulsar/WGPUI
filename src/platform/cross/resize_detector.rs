use crate::time_ext::Instant;
#[cfg(not(any(target_family = "wasm", target_os = "macos")))]
use device_query::{DeviceQuery, DeviceState};
use std::cell::Cell;
use std::time::Duration;

// Even device_query's checked constructor prompts for Accessibility on macOS.
#[cfg(target_os = "macos")]
pub(super) fn in_live_resize(window: &winit::window::Window) -> Option<bool> {
    use objc2_app_kit::NSView;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(RawWindowHandle::AppKit(handle)) = window.window_handle().map(|handle| handle.as_raw())
    else {
        return None;
    };
    // SAFETY: AppKit window handles are available only on the main thread.
    // The retained window owns this view throughout the query.
    Some(unsafe { handle.ns_view.cast::<NSView>().as_ref().inLiveResize() })
}

/// Resize events start detection. A live drag keeps it active across pauses,
/// and the idle deadline covers programmatic resizes and unavailable input.
pub struct ResizeDetector {
    /// Set when a resize event has been seen and we haven't confirmed the end yet.
    active: Cell<bool>,
    /// Deadline for the timer-based fallback (programmatic / non-mouse resizes).
    deadline: Cell<Option<Instant>>,
    /// Cached device_query state — cheap to call, avoids re-initializing each poll.
    /// `None` on Linux without an X display (pure Wayland), where `DeviceState::new`
    /// would panic; resizes then end on the idle deadline alone.
    #[cfg(not(any(target_family = "wasm", target_os = "macos")))]
    device_state: Option<DeviceState>,
}

/// Fallback idle period when global mouse state is unavailable or no button is held.
const IDLE_THRESHOLD: Duration = Duration::from_millis(150);

impl ResizeDetector {
    pub fn new() -> Self {
        Self {
            active: Cell::new(false),
            deadline: Cell::new(None),
            #[cfg(not(any(target_family = "wasm", target_os = "macos")))]
            device_state: DeviceState::checked_new(),
        }
    }

    /// Call on every `WindowEvent::Resized` from the winit event loop.
    pub fn on_resize_event(&self) {
        self.active.set(true);
        self.deadline.set(Some(Instant::now() + IDLE_THRESHOLD));
    }

    #[cfg(any(not(target_os = "macos"), test))]
    pub fn is_resizing(&self) -> bool {
        self.is_resizing_with(|| {
            #[cfg(not(any(target_family = "wasm", target_os = "macos")))]
            if let Some(device_state) = &self.device_state {
                // device_query numbers buttons from 1, starting with the left button.
                return device_state
                    .get_mouse()
                    .button_pressed
                    .get(1)
                    .copied()
                    .unwrap_or(false);
            }
            false
        })
    }

    pub(super) fn is_resizing_with(&self, live_drag: impl FnOnce() -> bool) -> bool {
        if !self.active.get() {
            return false;
        }

        if live_drag() {
            self.deadline.set(Some(Instant::now() + IDLE_THRESHOLD));
            return true;
        }

        match self.deadline.get() {
            Some(deadline) if Instant::now() < deadline => {
                // Could be a split-second between event and button release detection;
                // keep active until the deadline just to be safe.
                true
            }
            _ => {
                self.active.set(false);
                self.deadline.set(None);
                false
            }
        }
    }
}

impl Default for ResizeDetector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    fn without_device_state() -> ResizeDetector {
        ResizeDetector {
            active: Cell::new(false),
            deadline: Cell::new(None),
            #[cfg(not(target_os = "macos"))]
            device_state: None,
        }
    }

    // Avoid continuous redraws before a window changes size.
    #[test]
    fn unavailable_mouse_state_is_idle_until_a_resize() {
        let detector = without_device_state();

        assert!(!detector.is_resizing());
        detector.on_resize_event();
        assert!(detector.is_resizing());
    }

    // Programmatic resizes must settle without a mouse release.
    #[test]
    fn unavailable_mouse_state_finishes_after_idle_deadline() {
        let detector = without_device_state();
        detector.on_resize_event();
        detector.deadline.set(Some(Instant::now() - IDLE_THRESHOLD));

        assert!(!detector.is_resizing());
        assert!(!detector.active.get());
        assert!(detector.deadline.get().is_none());
        assert!(!detector.is_resizing());
    }

    // A burst of size changes must not flush deferred work midway through.
    #[test]
    fn further_resize_events_extend_the_idle_deadline() {
        let detector = without_device_state();
        detector.on_resize_event();
        detector.deadline.set(Some(Instant::now() - IDLE_THRESHOLD));

        detector.on_resize_event();

        assert!(detector.is_resizing());
    }

    // Pausing at the window edge must not flush deferred work before release.
    #[test]
    fn live_drag_survives_idle_and_settles_after_release() {
        let detector = without_device_state();
        detector.on_resize_event();
        detector.deadline.set(Some(Instant::now() - IDLE_THRESHOLD));

        assert!(detector.is_resizing_with(|| true));
        assert!(detector.is_resizing_with(|| false));
        detector.deadline.set(Some(Instant::now() - IDLE_THRESHOLD));
        assert!(!detector.is_resizing_with(|| false));
    }
}
