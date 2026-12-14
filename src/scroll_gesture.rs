use std::{any::Any, panic::Location, rc::Weak, time::Duration};

use crate::{
    GlobalElementId, IsZero as _, Modifiers, ScrollWheelEvent, TouchPhase, px, time_ext::Instant,
};

const WHEEL_PAUSE: Duration = Duration::from_millis(160);
// Winit labels the start of macOS momentum as another Started event, with
// no separate momentum bit. Its immediate restart after lift is still the
// gesture that just ended.
const MAC_MOMENTUM_HANDOFF: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub(crate) enum ScrollTarget {
    State(Weak<dyn Any>),
    Listener {
        element: GlobalElementId,
        location: &'static Location<'static>,
        index: usize,
    },
}

impl PartialEq for ScrollTarget {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::State(a), Self::State(b)) => Weak::ptr_eq(a, b),
            (
                Self::Listener {
                    element: a,
                    location: b,
                    index: c,
                },
                Self::Listener {
                    element: x,
                    location: y,
                    index: z,
                },
            ) => a == x && b == y && c == z,
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct ScrollGesture {
    pub owner: Option<ScrollTarget>,
    previous: Option<(Instant, TouchPhase, bool, Modifiers)>,
    has_phases: bool,
}

impl ScrollGesture {
    pub(crate) fn begin(&mut self, event: &ScrollWheelEvent, now: Instant, coast: bool) {
        if coast {
            return;
        }

        let precise = event.delta.precise();
        let within_gesture = self
            .previous
            .is_some_and(|(at, phase, was_precise, modifiers)| {
                let pause = now.saturating_duration_since(at);
                if phase == TouchPhase::Cancelled
                    || precise != was_precise
                    || modifiers != event.modifiers
                {
                    return false;
                }
                if phase == TouchPhase::Ended {
                    return cfg!(target_os = "macos")
                        && precise
                        && pause <= MAC_MOMENTUM_HANDOFF
                        && event.touch_phase == TouchPhase::Started
                        && Self::has_delta(event);
                }
                event.touch_phase != TouchPhase::Started
                    && (self.has_phases || pause <= WHEEL_PAUSE)
            });
        if !within_gesture {
            self.owner = None;
            self.has_phases = false;
        }
        self.has_phases |= precise && event.touch_phase == TouchPhase::Started;
        self.previous = Some((now, event.touch_phase, precise, event.modifiers));
    }

    pub(crate) fn can_latch(event: &ScrollWheelEvent) -> bool {
        !matches!(event.touch_phase, TouchPhase::Cancelled | TouchPhase::Ended)
            && Self::has_delta(event)
    }

    fn has_delta(event: &ScrollWheelEvent) -> bool {
        let delta = event.delta.pixel_delta(px(1.));
        !delta.x.is_zero() || !delta.y.is_zero()
    }
}
