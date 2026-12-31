//! An element that keeps a panic in its child to itself.

use std::rc::Rc;

use crate::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, ParentElement as _, Pixels, SharedString, Style, Styled as _, Window, div, relative,
};

/// Asks a failed [`PanicBoundary`] to draw its child again.
pub type RetryPanicked = Rc<dyn Fn(&mut Window, &mut App)>;

type Fallback = Box<dyn Fn(SharedString, RetryPanicked, &mut Window, &mut App) -> AnyElement>;

/// Draw `child` so that a panic in its rendering, layout, prepaint or paint
/// replaces it with a fallback instead of taking the window down.
///
/// The boundary fills the space its parent gives it, and lays `child` out in
/// that space; the child's own size does not reach the parent. `id` tells
/// boundaries apart: one that failed stays failed while it keeps its id and
/// its place in the tree, until it is asked to try again.
///
/// It covers drawing only. A panic in an event listener, a task or a tooltip
/// goes where it went before. A child must also leave the app's own state
/// usable when it panics: a lock it poisons stays poisoned.
pub fn panic_boundary(id: impl Into<ElementId>, child: impl IntoElement) -> PanicBoundary {
    PanicBoundary {
        id: id.into(),
        child: Some(child.into_any_element()),
        fallback: Box::new(|message, _, _, _| {
            div()
                .size_full()
                .child(SharedString::from(format!(
                    "This view could not be drawn: {message}"
                )))
                .into_any_element()
        }),
    }
}

/// The element [`panic_boundary`] makes.
pub struct PanicBoundary {
    id: ElementId,
    child: Option<AnyElement>,
    fallback: Fallback,
}

impl PanicBoundary {
    /// What to show in place of a child that panicked, given what it said and
    /// how to try again.
    pub fn fallback<E: IntoElement>(
        mut self,
        fallback: impl Fn(SharedString, RetryPanicked, &mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.fallback = Box::new(move |message, retry, window, cx| {
            fallback(message, retry, window, cx).into_any_element()
        });
        self
    }
}

impl IntoElement for PanicBoundary {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for PanicBoundary {
    type RequestLayoutState = ();
    /// What was prepainted, and whether it is the child.
    type PrepaintState = (AnyElement, bool);

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        style.min_size.width = Pixels::ZERO.into();
        style.min_size.height = Pixels::ZERO.into();
        style.flex_grow = 1.0;
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> (AnyElement, bool) {
        let id = id.expect("a boundary has an id").clone();
        let failed = window.panic_boundaries.failed.get(&id).cloned();
        let is_child = failed.is_none();
        let mut element = match failed {
            Some(message) => {
                let boundary = id.clone();
                let retry: RetryPanicked = Rc::new(move |window: &mut Window, _: &mut App| {
                    window.retry_panic_boundary(&boundary);
                });
                (self.fallback)(message, retry, window, cx)
            }
            None => {
                window.panic_boundaries.open.push(id);
                self.child.take().expect("prepainted once")
            }
        };
        // The child is rendered, laid out and prepainted here, inside the
        // boundary, not by the parent's walk.
        element.layout_as_root(bounds.size.into(), window, cx);
        element.prepaint_at(bounds.origin, window, cx);
        if is_child {
            window.panic_boundaries.open.pop();
        }
        (element, is_child)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        (element, is_child): &mut (AnyElement, bool),
        window: &mut Window,
        cx: &mut App,
    ) {
        if *is_child {
            let id = id.expect("a boundary has an id").clone();
            window.panic_boundaries.open.push(id);
            element.paint(window, cx);
            window.panic_boundaries.open.pop();
        } else {
            element.paint(window, cx);
        }
    }
}
