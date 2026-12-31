//! Drawing again after a panic inside a [`crate::PanicBoundary`].
//!
//! A panic part way through a draw leaves the frame half built: stacks open,
//! a dispatch tree with nodes that were never closed, a scene with a layer
//! still recording. None of it is repaired. The whole frame is thrown away,
//! the boundary the panic came through is marked failed, and the frame is
//! drawn again from the start with every view rebuilt. The second draw shows
//! the boundary's fallback in place of its child.

use std::{any::Any, mem, panic::resume_unwind};

use collections::FxHashMap;
use smallvec::SmallVec;

use crate::{App, GlobalElementId, Invalidation, SharedString, TaffyLayoutEngine, Window};

/// The boundaries of one window.
#[derive(Default)]
pub(crate) struct PanicBoundaries {
    /// Those whose children are being drawn, the outermost first. A panic
    /// leaves the ones it unwound through here.
    pub(crate) open: SmallVec<[GlobalElementId; 4]>,
    /// Those whose child panicked, with what it said.
    pub(crate) failed: FxHashMap<GlobalElementId, SharedString>,
}

/// What a panic was raised with, as far as it is text.
fn message(payload: &(dyn Any + Send)) -> SharedString {
    if let Some(text) = payload.downcast_ref::<&str>() {
        SharedString::from(*text)
    } else if let Some(text) = payload.downcast_ref::<String>() {
        SharedString::from(text.clone())
    } else {
        SharedString::from("panic without a message")
    }
}

impl Window {
    /// Run `draw`, and run it again for each boundary whose child panics in
    /// it. A panic that came through no boundary goes on up.
    pub(crate) fn draw_past_panics(
        &mut self,
        cx: &mut App,
        mut draw: impl FnMut(&mut Self, &mut App),
    ) {
        loop {
            self.panic_boundaries.open.clear();
            // `catch_panic`, not `catch_unwind`: the panic unwound through updates
            // of the app that were never finished, and effects wait for them.
            let Err(payload) = cx.catch_panic(|cx| draw(self, cx)) else {
                return;
            };
            let Some(failed) = self.panic_boundaries.open.pop() else {
                resume_unwind(payload);
            };
            // A failed boundary does not draw its child, so it cannot be open
            // again. Going on would draw for ever.
            if self.panic_boundaries.failed.contains_key(&failed) {
                resume_unwind(payload);
            }
            let message = message(payload.as_ref());
            log::error!("a part of the window could not be drawn and was replaced: {message}");
            self.abandon_frame();
            self.panic_boundaries.failed.insert(failed, message);
        }
    }

    /// Throw away the frame being drawn and everything the walk had open, so
    /// that the next walk starts as a first one would and rebuilds everything.
    fn abandon_frame(&mut self) {
        // Element state is moved from the last frame into the one being built
        // as each element is reached. It goes back, or elements drawn before
        // the panic would lose their scroll positions and the like.
        let reached = mem::take(&mut self.next_frame.element_states);
        self.rendered_frame.element_states.extend(reached);
        self.next_frame.clear();
        self.reset_draw_stacks();
        // Cached views and layers may have handed their listeners to the frame
        // just thrown away, or hold half a recording.
        self.window_invalidation = Invalidation::all();
        for layer in self.layers.values_mut() {
            layer.needs |= Invalidation::all();
        }
        self.isolated_views.clear();
    }

    /// Close everything a walk that unwound left open. Between draws all of it
    /// is empty.
    pub(crate) fn reset_draw_stacks(&mut self) {
        self.element_id_stack.clear();
        self.instance_id_stack.clear();
        self.text_style_stack.clear();
        self.rendered_entity_stack.clear();
        self.element_offset_stack.clear();
        self.retained_layer_stack.clear();
        self.hitbox_layer_stack.clear();
        self.content_mask_stack.clear();
        self.image_cache_stack.clear();
        self.rem_size_override_stack.clear();
        self.element_opacity = 1.0;
        self.pending_layer_origins.clear();
        self.requested_autoscroll = None;
        self.nested_view_cache_suppressed = false;
        self.isolated_rerendering = false;
        self.isolated_hitbox_ids.clear();
        // A panic while measuring unwinds with the engine taken out.
        match self.layout_engine.as_mut() {
            Some(engine) => engine.clear(),
            None => self.layout_engine = Some(TaffyLayoutEngine::new()),
        }
    }

    /// Let the boundary `id` draw its child again, from the next frame.
    pub fn retry_panic_boundary(&mut self, id: &GlobalElementId) {
        if self.panic_boundaries.failed.remove(id).is_some() {
            self.refresh();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use crate::{
        AnyElement, AppContext as _, AvailableSpace, Bounds, Context, Element, ElementId, Entity,
        GlobalElementId, InspectorElementId, InteractiveElement as _, IntoElement, LayoutId,
        Modifiers, ParentElement as _, Pixels, Render, StatefulInteractiveElement as _,
        StyleRefinement, Styled as _, TestAppContext, VisualTestContext, Window, deferred, div,
        panic_boundary, px,
    };

    /// Where [`Bomb`] goes off.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Phase {
        Render,
        RequestLayout,
        Measure,
        Prepaint,
        Paint,
        Popover,
    }

    #[derive(Clone, Default)]
    struct Fuse(Rc<Cell<Option<Phase>>>);

    impl Fuse {
        fn check(&self, at: Phase) {
            if self.0.get() == Some(at) {
                panic!("set off in {at:?}");
            }
        }
    }

    /// An element that panics in the phase its fuse names.
    struct Bomb(Fuse);

    impl IntoElement for Bomb {
        type Element = Self;
        fn into_element(self) -> Self {
            self
        }
    }

    impl Element for Bomb {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            None
        }

        fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            window: &mut Window,
            cx: &mut crate::App,
        ) -> (LayoutId, ()) {
            self.0.check(Phase::RequestLayout);
            let fuse = self.0.clone();
            let id = window.request_measured_layout(
                Default::default(),
                move |_, _: crate::Size<AvailableSpace>, _, _| {
                    fuse.check(Phase::Measure);
                    crate::size(px(10.), px(10.))
                },
            );
            let _ = cx;
            (id, ())
        }

        fn prepaint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut Window,
            _: &mut crate::App,
        ) {
            self.0.check(Phase::Prepaint);
        }

        fn paint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut (),
            _: &mut Window,
            _: &mut crate::App,
        ) {
            self.0.check(Phase::Paint);
        }
    }

    /// A panel that draws scoped state, key contexts and masks around a bomb,
    /// so that a panic unwinds with several of them open.
    struct Panel(Fuse);

    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0.check(Phase::Render);
            let popover = self.0.clone();
            div()
                .id("panel")
                .key_context("Panel")
                .size_full()
                .overflow_scroll()
                .text_size(px(11.))
                .child(div().w(px(20.)).h(px(20.)).child("text"))
                .child(Bomb(self.0.clone()))
                .child(deferred(Popover(popover)))
                .debug_selector(|| "child".into())
        }
    }

    /// Deferred content that panics when the fuse says so.
    struct Popover(Fuse);

    impl IntoElement for Popover {
        type Element = crate::Div;
        fn into_element(self) -> crate::Div {
            let fuse = self.0;
            div().child(crate::canvas(
                move |_, _, _| fuse.check(Phase::Popover),
                |_, _, _, _| {},
            ))
        }
    }

    /// A neighbour that counts its clicks and its draws' own state.
    struct Neighbour {
        clicks: Rc<Cell<u32>>,
        keys: Rc<Cell<u32>>,
        state: Rc<Cell<u32>>,
        focus: crate::FocusHandle,
    }

    impl Render for Neighbour {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            // Kept in element state: set on the first frame only.
            let made = self.state.clone();
            window.use_keyed_state("kept", cx, move |_, _| {
                made.set(made.get() + 1);
            });
            let clicks = self.clicks.clone();
            let keys = self.keys.clone();
            div()
                .id("neighbour")
                .track_focus(&self.focus)
                .on_key_down(move |_, _, _| keys.set(keys.get() + 1))
                .size_full()
                .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                .debug_selector(|| "neighbour".into())
        }
    }

    struct Root {
        first: Entity<Panel>,
        second: Entity<Panel>,
        neighbour: Entity<Neighbour>,
        /// The second panel inside a boundary of its own, inside the first's.
        nested: bool,
    }

    impl Root {
        fn bounded(
            name: &'static str,
            child: impl IntoElement,
            retry: Rc<Cell<Option<crate::RetryPanicked>>>,
        ) -> AnyElement {
            panic_boundary(name, child)
                .fallback(move |_, again, _, _| {
                    retry.set(Some(again));
                    div().size_full().debug_selector(move || format!("failed-{name}"))
                })
                .into_any_element()
        }
    }

    thread_local! {
        static RETRY: Rc<Cell<Option<crate::RetryPanicked>>> = Default::default();
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let retry = RETRY.with(Clone::clone);
            let cell = |child: AnyElement| div().w(px(100.)).h(px(100.)).child(child);
            let first: AnyElement = if self.nested {
                let inner = Self::bounded("inner", self.second.clone(), retry.clone());
                Self::bounded(
                    "outer",
                    div()
                        .size_full()
                        .child(div().h(px(50.)).child(self.first.clone()))
                        .child(div().h(px(50.)).child(inner)),
                    retry.clone(),
                )
            } else {
                Self::bounded("outer", self.first.clone(), retry.clone())
            };
            let second = (!self.nested)
                .then(|| cell(Self::bounded("second", self.second.clone(), retry.clone())));
            let mut kept = StyleRefinement::default();
            kept.size.width = Some(px(100.).into());
            kept.size.height = Some(px(100.).into());
            div()
                .flex()
                .size_full()
                .child(cell(first))
                .children(second)
                .child(crate::AnyView::from(self.neighbour.clone()).cached(kept))
        }
    }

    struct Fixture {
        first: Fuse,
        second: Fuse,
        clicks: Rc<Cell<u32>>,
        keys: Rc<Cell<u32>>,
        state_made: Rc<Cell<u32>>,
        root: Entity<Root>,
    }

    fn open(cx: &mut TestAppContext, nested: bool) -> (Fixture, &mut VisualTestContext) {
        let (first, second) = (Fuse::default(), Fuse::default());
        let (clicks, state_made) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let keys = Rc::new(Cell::new(0));
        let (a, b, c, s, k) = (
            first.clone(),
            second.clone(),
            clicks.clone(),
            state_made.clone(),
            keys.clone(),
        );
        let (root, cx) = cx.add_window_view(move |_, cx| Root {
            first: cx.new(|_| Panel(a)),
            second: cx.new(|_| Panel(b)),
            neighbour: cx.new(|cx| Neighbour {
                clicks: c,
                keys: k,
                state: s,
                focus: cx.focus_handle(),
            }),
            nested,
        });
        cx.run_until_parked();
        (
            Fixture {
                first,
                second,
                clicks,
                keys,
                state_made,
                root,
            },
            cx,
        )
    }

    fn redraw(fixture: &Fixture, cx: &mut VisualTestContext) {
        fixture.root.update(cx, |root, cx| {
            root.first.update(cx, |_, cx| cx.notify());
            root.second.update(cx, |_, cx| cx.notify());
            cx.notify();
        });
        cx.run_until_parked();
    }

    /// The neighbour is on screen, takes a click and kept its element state.
    fn neighbour_is_well(fixture: &Fixture, cx: &mut VisualTestContext) {
        let at = cx.debug_bounds("neighbour").expect("drawn").center();
        let before = fixture.clicks.get();
        cx.simulate_click(at, Modifiers::default());
        assert_eq!(fixture.clicks.get(), before + 1, "its listener is live");
        assert_eq!(fixture.state_made.get(), 1, "its state was kept");
        // The click gave it the keyboard: keys reach it through the rebuilt
        // dispatch tree.
        let before = fixture.keys.get();
        cx.simulate_keystrokes("a");
        assert_eq!(fixture.keys.get(), before + 1, "it takes keys");
    }

    fn retry(cx: &mut VisualTestContext) {
        let again = RETRY.with(|retry| retry.take()).expect("a fallback was drawn");
        cx.update(|window, cx| again(window, cx));
        cx.run_until_parked();
    }

    const PHASES: [Phase; 6] = [
        Phase::Render,
        Phase::RequestLayout,
        Phase::Measure,
        Phase::Prepaint,
        Phase::Paint,
        Phase::Popover,
    ];

    #[crate::test]
    fn a_panic_in_any_phase_costs_only_its_boundary(cx: &mut TestAppContext) {
        for phase in PHASES {
            let (fixture, cx) = open(cx, false);
            assert!(cx.debug_bounds("failed-outer").is_none());
            fixture.first.0.set(Some(phase));
            redraw(&fixture, cx);
            assert!(cx.debug_bounds("failed-outer").is_some(), "{phase:?}");
            assert!(cx.debug_bounds("failed-second").is_none(), "{phase:?}");
            assert!(cx.debug_bounds("child").is_some(), "{phase:?}");
            neighbour_is_well(&fixture, cx);
            // The frames after it are ordinary ones.
            redraw(&fixture, cx);
            assert!(cx.debug_bounds("failed-outer").is_some(), "{phase:?}");
            neighbour_is_well(&fixture, cx);
        }
    }

    #[crate::test]
    fn a_retried_child_is_drawn_again_and_may_panic_again(cx: &mut TestAppContext) {
        for phase in PHASES {
            let (fixture, cx) = open(cx, false);
            for _ in 0..3 {
                fixture.first.0.set(Some(phase));
                redraw(&fixture, cx);
                assert!(cx.debug_bounds("failed-outer").is_some(), "{phase:?}");
                // Still broken: trying again fails again.
                retry(cx);
                assert!(cx.debug_bounds("failed-outer").is_some(), "{phase:?}");
                fixture.first.0.set(None);
                retry(cx);
                assert!(cx.debug_bounds("failed-outer").is_none(), "{phase:?}");
                neighbour_is_well(&fixture, cx);
            }
        }
    }

    #[crate::test]
    fn two_boundaries_can_fail_in_one_frame(cx: &mut TestAppContext) {
        let (fixture, cx) = open(cx, false);
        fixture.first.0.set(Some(Phase::Paint));
        fixture.second.0.set(Some(Phase::Prepaint));
        redraw(&fixture, cx);
        assert!(cx.debug_bounds("failed-outer").is_some());
        assert!(cx.debug_bounds("failed-second").is_some());
        neighbour_is_well(&fixture, cx);
    }

    #[crate::test]
    fn the_innermost_of_nested_boundaries_takes_the_panic(cx: &mut TestAppContext) {
        for phase in PHASES {
            let (fixture, cx) = open(cx, true);
            fixture.second.0.set(Some(phase));
            redraw(&fixture, cx);
            assert!(cx.debug_bounds("failed-inner").is_some(), "{phase:?}");
            assert!(cx.debug_bounds("failed-outer").is_none(), "{phase:?}");
            neighbour_is_well(&fixture, cx);
            // A panic beside the inner one, later, takes the outer.
            fixture.first.0.set(Some(phase));
            redraw(&fixture, cx);
            assert!(cx.debug_bounds("failed-outer").is_some(), "{phase:?}");
            neighbour_is_well(&fixture, cx);
        }
    }

    /// A view that refreshes by itself is re-rendered before the walk; a panic
    /// there ends up with the boundary above it all the same.
    #[crate::test]
    fn an_isolated_view_that_panics_costs_its_boundary(cx: &mut TestAppContext) {
        struct Holder(Entity<Panel>);
        impl Render for Holder {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let mut kept = StyleRefinement::default();
                kept.size.width = Some(px(100.).into());
                kept.size.height = Some(px(100.).into());
                let view = crate::AnyView::from(self.0.clone()).cached(kept).isolated();
                div().size_full().child(
                    panic_boundary("outer", view).fallback(|_, _, _, _| {
                        div().size_full().debug_selector(|| "failed-outer".into())
                    }),
                )
            }
        }
        for phase in [Phase::Render, Phase::Measure, Phase::Prepaint, Phase::Paint] {
            let fuse = Fuse::default();
            let held = fuse.clone();
            let mut panel = None;
            let (_, cx) = cx.add_window_view(|_, cx| {
                let made = cx.new(|_| Panel(held));
                panel = Some(made.clone());
                Holder(made)
            });
            let panel = panel.expect("made with the window");
            cx.run_until_parked();
            panel.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            fuse.0.set(Some(phase));
            panel.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            assert!(cx.debug_bounds("failed-outer").is_some(), "{phase:?}");
        }
    }

    #[crate::test]
    #[should_panic(expected = "set off in")]
    fn a_panic_under_no_boundary_goes_on(cx: &mut TestAppContext) {
        let fuse = Fuse::default();
        let held = fuse.clone();
        let (panel, cx) = cx.add_window_view(move |_, _| Panel(held));
        cx.run_until_parked();
        fuse.0.set(Some(Phase::Prepaint));
        panel.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
}
