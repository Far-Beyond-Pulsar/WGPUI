//! In-place re-rendering of isolation boundaries ([`AnyView::isolated`]).
//!
//! # The problem
//!
//! `cx.notify()` on a view marks every view above it dirty, and every cached
//! ancestor's dependency set is cumulative over its subtree, so it fails its
//! cache test too. A leaf that changes ten times a second therefore rebuilds the
//! whole chain of panels above it ten times a second, which is exactly what
//! the retained-layer work was meant to end (`docs/retained-layers.md`, "No
//! unconditional upward propagation") but nothing could yet request.
//!
//! # What an isolation boundary does
//!
//! A cached view that asked to be isolated is its own retained layer already.
//! Its ancestors do not need to *rebuild* to show new content, only to
//! *composite* its layer, and compositing reads the layer's items at the moment
//! it happens. So:
//!
//! 1. The boundary's dependencies are not folded into its ancestors' sets, and
//!    the dirty walk ends at it ([`Window::mark_view_dirty`]).
//! 2. At the start of the draw, [`Window::rerecord_isolated_views`] re-renders
//!    each invalidated boundary on its own: `render`, layout at its remembered
//!    bounds, prepaint, paint into its layer. The frame arrays the walk is about
//!    to build are not touched; the work happens in a scratch frame whose only
//!    product is the layer's new items.
//! 3. The walk then replays the ancestors as usual, and their composite picks
//!    the new items up.
//!
//! # Its interactive surface
//!
//! The walk replays the boundary's hitboxes and listeners from last frame. The
//! re-render therefore hands out the hitbox ids the walk recorded for it, in
//! order, and puts its own mouse listeners, cursor styles, input handlers,
//! tooltips and key listeners in place of the recorded ones, so what it paints
//! (a hover style) and what the walk replays (a hover listener remembering
//! whether it was hovered) describe the same moment. What is cached inside it is
//! replayed into the scratch frame and comes back the same way. A re-render
//! whose hitboxes or listeners do not pair one for one with the record changed
//! structure, and falls back to its ancestors, as a height change (which they
//! must lay out for) does. Focus order and deferred draws are still the walk's.

use super::*;
use crate::AnyWeakView;

/// What the window remembers about an isolation boundary between visits by the
/// element walk. Written by the walk, read by the in-place re-render.
pub(crate) struct IsolatedViewRecord {
    view: AnyWeakView,
    global_id: GlobalElementId,
    pub(crate) layer_key: LayerKey,
    bounds: Bounds<Pixels>,
    content_mask: ContentMask<Pixels>,
    text_style_stack: Vec<TextStyleRefinement>,
    /// Entities the view reads. Kept here, out of its ancestors' sets, and still
    /// reported to the window so a notify on any of them finds something to
    /// invalidate.
    pub(crate) accessed: FxHashSet<EntityId>,
    auto_height: bool,
}

impl Window {
    /// Whether `view` was already re-rendered in place during this draw.
    pub(crate) fn isolated_view_is_fresh(&self, view: EntityId) -> bool {
        self.isolated_fresh.contains(&view)
    }

    /// The next invalidation of `view` must reach its ancestors (its size
    /// changed, so they have to lay out again).
    pub(crate) fn request_isolated_relayout(&mut self, view: EntityId) {
        self.isolated_relayout.insert(view);
    }

    /// Record that the element walk visited an isolation boundary.
    ///
    /// `rebuilt` is false for a cache hit, which can keep the text style stack it
    /// already has: a change there would have been a miss.
    pub(crate) fn note_isolated_view(
        &mut self,
        view: &AnyView,
        global_id: &GlobalElementId,
        bounds: Bounds<Pixels>,
        content_mask: ContentMask<Pixels>,
        accessed: FxHashSet<EntityId>,
        auto_height: bool,
        rebuilt: bool,
    ) {
        let entity = view.entity_id();
        let layer_key = LayerKey::from_global_element_id(global_id);
        match self.isolated_views.get_mut(&entity) {
            Some(record) => {
                record.bounds = bounds;
                record.content_mask = content_mask;
                record.accessed = accessed;
                record.auto_height = auto_height;
                record.layer_key = layer_key;
                if rebuilt || record.global_id != *global_id {
                    record.global_id = global_id.clone();
                    record.text_style_stack = self.text_style_stack.clone();
                }
            }
            None => {
                self.isolated_views.insert(
                    entity,
                    IsolatedViewRecord {
                        view: view.downgrade(),
                        global_id: global_id.clone(),
                        layer_key,
                        bounds,
                        content_mask,
                        text_style_stack: self.text_style_stack.clone(),
                        accessed,
                        auto_height,
                    },
                );
            }
        }
    }

    /// Re-render, in place, every isolation boundary that was invalidated since
    /// the last draw. Runs before the element walk.
    pub(crate) fn rerecord_isolated_views(&mut self, cx: &mut App) {
        if self.isolated_views.is_empty() {
            return;
        }
        // A boundary whose layer is gone (evicted, or its view left the tree)
        // has nothing to patch.
        let layers = &self.layers;
        self.isolated_views
            .retain(|_, record| layers.contains_key(&record.layer_key));

        let due: Vec<EntityId> = self
            .isolated_views
            .iter()
            .filter(|(id, record)| {
                self.dirty_views.contains(id)
                    || self.accessed_entity_invalidated(&record.accessed)
                    // The renderer asked for this layer to be recorded again (slab
                    // eviction or overflow): nothing else would, while the walk
                    // replays its ancestors.
                    || self
                        .layers
                        .get(&record.layer_key)
                        .is_some_and(|layer| !layer.needs.is_empty())
            })
            .map(|(id, _)| *id)
            .collect();
        if due.is_empty() {
            return;
        }

        let can_patch = crate::layer::layers_enabled()
            && self.view_cache_available()
            && !self.is_inspector_picking(cx);

        for id in due {
            if can_patch && self.rerecord_isolated_view(id, cx) {
                crate::render_stats::count("isolated view: re-rendered in place");
            } else {
                crate::render_stats::count("isolated view: fell back to ancestors");
                self.invalidate_through_ancestors(id);
            }
        }
    }

    /// Treat `view` as an ordinary view for this draw: dirty everything above it
    /// so the walk rebuilds the whole chain.
    fn invalidate_through_ancestors(&mut self, view: EntityId) {
        self.dirty_views.remove(&view);
        self.isolated_relayout.insert(view);
        self.mark_view_dirty(view);
        self.isolated_relayout.remove(&view);
        self.dirty_views.insert(view);
    }

    /// Re-render one boundary into its layer. Returns false, having changed
    /// nothing visible, when it cannot be done safely.
    fn rerecord_isolated_view(&mut self, id: EntityId, cx: &mut App) -> bool {
        let Some(record) = self.isolated_views.get(&id) else {
            return true;
        };
        let Some(view) = record.view.upgrade() else {
            self.isolated_views.remove(&id);
            return true;
        };
        let Some(layer) = self.layers.get(&record.layer_key) else {
            return false;
        };
        // Only a layer that holds primitive content and sits where it was last
        // recorded can be patched: a texture-retained one has baked pixels, and
        // one that moved is the walk's business.
        if !layer.has_content()
            || layer.texture_retained
            || layer.cache_key.bounds != record.bounds
        {
            crate::render_stats::count("isolated view: fell back (layer unusable)");
            return false;
        }

        let layer_key = record.layer_key;
        let cache_key = layer.cache_key.clone();
        let bounds = record.bounds;
        let auto_height = record.auto_height;
        let global_id = record.global_id.clone();
        let mask = record.content_mask.clone();
        let text_style_stack = record.text_style_stack.clone();

        // Where the walk put this view's hitboxes and listeners, which it will
        // replay this frame. The re-render reuses those hitbox ids and puts its
        // own listeners in their place, so hover styles, the hit test and the
        // listeners (a hover listener remembers whether it was hovered) all
        // describe the same moment. Without a record there is nothing to
        // patch.
        let Some((recorded_prepaint, recorded_paint)) = self.rendered_view_ranges(layer_key) else {
            crate::render_stats::count("isolated view: fell back (no record)");
            return false;
        };
        let recorded_hitboxes =
            recorded_prepaint.start.hitboxes_index..recorded_prepaint.end.hitboxes_index;
        let Some(recorded_ids) = self.rendered_frame.hitboxes.get(recorded_hitboxes) else {
            return false;
        };
        self.isolated_hitbox_ids = recorded_ids.iter().map(|hitbox| hitbox.id).collect();
        let expected_hitboxes = self.isolated_hitbox_ids.len();

        // Everything this does to the frame lands in a scratch frame.
        let mut scratch = self.isolated_scratch.take().unwrap_or_else(|| {
            Box::new(Frame::new(DispatchTree::new(
                cx.keymap.clone(),
                cx.actions.clone(),
            )))
        });
        mem::swap(&mut self.next_frame, &mut *scratch);
        let saved_ids = mem::replace(
            &mut self.element_id_stack,
            global_id.0.iter().cloned().collect(),
        );
        let saved_text = mem::replace(&mut self.text_style_stack, text_style_stack);
        let saved_mask = mem::replace(&mut self.content_mask_stack, vec![mask]);
        // Opacity multiplies into every colour at paint time, so it has to be what
        // the walk would have had.
        let saved_opacity = mem::replace(&mut self.element_opacity, cache_key.opacity);
        let phase = self.invalidator.draw_phase();

        let _arena_scope = ElementArenaScope::enter(cx.element_arena());
        self.invalidator.set_phase(DrawPhase::Prepaint);
        self.isolated_rerendering = true;
        // A panic here must not leave the scratch frame in place of the real one.
        // It is caught, everything is put back, and the walk then renders the
        // view under whatever panic boundary it has.
        let (drawn, accessed) = cx.detect_accessed_entities_with(false, |cx| {
            cx.catch_panic(|cx| self.with_rendered_view(id, |window| {
                let mut element = view.render_element(window, cx);
                let measured = if auto_height {
                    // Content height at this width, as the walk measures it.
                    let available = size(
                        AvailableSpace::Definite(bounds.size.width),
                        AvailableSpace::MaxContent,
                    );
                    Some(element.layout_as_root(available, window, cx).height)
                } else {
                    element.layout_as_root(bounds.size.into(), window, cx);
                    None
                };
                element.prepaint_at(bounds.origin, window, cx);
                (element, measured)
            }))
        });
        let (element, measured, mut panicked) = match drawn {
            Ok((element, measured)) => (Some(element), measured, false),
            Err(_) => (None, None, true),
        };

        // A different height is for the ancestors to lay out around.
        let resized = measured.is_some_and(|height| (height - bounds.size.height).abs() > px(0.5));
        // A different set of hitboxes is a different structure: the walk's
        // listeners could not be patched one for one.
        let same_hitboxes = self.isolated_hitbox_ids.is_empty()
            && self.next_frame.hitboxes.len() == expected_hitboxes;
        self.isolated_hitbox_ids.clear();
        if let Some(mut element) = element
            && !resized
            && same_hitboxes
        {
            self.invalidator.set_phase(DrawPhase::Paint);
            panicked = cx
                .catch_panic(|cx| {
                    self.with_rendered_view(id, |window| {
                        window.record_layer(layer_key, cache_key, LayerPolicy::compat(), |window| {
                            element.paint(window, cx)
                        });
                    })
                })
                .is_err();
        }

        self.element_id_stack = saved_ids;
        self.text_style_stack = saved_text;
        self.content_mask_stack = saved_mask;
        self.element_opacity = saved_opacity;
        mem::swap(&mut self.next_frame, &mut *scratch);
        self.isolated_rerendering = false;
        if panicked {
            self.reset_draw_stacks();
        }

        // Element state the subtree used moved from the previous frame into the
        // scratch one; hand it to the real frame, or it would be swept.
        self.next_frame
            .element_states
            .extend(scratch.element_states.drain());
        self.next_frame
            .accessed_element_states
            .extend(scratch.accessed_element_states.drain(..));

        if panicked {
            scratch.clear();
            self.isolated_scratch = Some(scratch);
            if let Some(layer) = self.layers.get_mut(&layer_key) {
                layer.needs |= Invalidation::all();
            }
            self.invalidator.set_phase(phase);
            return false;
        }

        // Put the re-render's listeners where the walk will replay them from.
        let mut patched = false;
        if !resized && same_hitboxes {
            // Tagged elements that moved inside the view are read where the
            // re-render put them.
            #[cfg(any(test, feature = "test-support"))]
            {
                let tagged =
                    recorded_paint.start.debug_bounds_index..recorded_paint.end.debug_bounds_index;
                if tagged.len() == scratch.debug_bounds.len()
                    && tagged.end <= self.rendered_frame.debug_bounds.len()
                {
                    self.rendered_frame.debug_bounds[tagged]
                        .clone_from_slice(&scratch.debug_bounds);
                }
            }
            let controls = recorded_paint.start.accessible_controls_index..recorded_paint.end.accessible_controls_index;
            let listeners = recorded_paint.start.mouse_listeners_index
                ..recorded_paint.end.mouse_listeners_index;
            let cursors =
                recorded_paint.start.cursor_styles_index..recorded_paint.end.cursor_styles_index;
            let inputs =
                recorded_paint.start.input_handlers_index..recorded_paint.end.input_handlers_index;
            let tooltips =
                recorded_prepaint.start.tooltips_index..recorded_prepaint.end.tooltips_index;
            let scratch_nodes = scratch.dispatch_tree.len();
            let rendered = &mut self.rendered_frame;
            if controls.len() == scratch.accessible_controls.len()
                && controls.end <= rendered.accessible_controls.len()
                && listeners.len() == scratch.mouse_listeners.len()
                && listeners.end <= rendered.mouse_listeners.len()
                && cursors.len() == scratch.cursor_styles.len()
                && cursors.end <= rendered.cursor_styles.len()
                && inputs.len() == scratch.input_handlers.len()
                && inputs.end <= rendered.input_handlers.len()
                && tooltips.len() == scratch.tooltip_requests.len()
                && tooltips.end <= rendered.tooltip_requests.len()
                && rendered.dispatch_tree.replace_paint_listeners(
                    recorded_prepaint.start.dispatch_tree_index
                        ..recorded_prepaint.end.dispatch_tree_index,
                    &mut scratch.dispatch_tree,
                    0..scratch_nodes,
                )
            {
                rendered.accessible_controls[controls].clone_from_slice(&scratch.accessible_controls);
                for (slot, listener) in rendered.mouse_listeners[listeners]
                    .iter_mut()
                    .zip(scratch.mouse_listeners.drain(..))
                {
                    *slot = listener;
                }
                for (slot, cursor) in rendered.cursor_styles[cursors]
                    .iter_mut()
                    .zip(scratch.cursor_styles.drain(..))
                {
                    *slot = cursor;
                }
                for (slot, handler) in rendered.input_handlers[inputs]
                    .iter_mut()
                    .zip(scratch.input_handlers.drain(..))
                {
                    *slot = handler;
                }
                for (slot, tooltip) in rendered.tooltip_requests[tooltips]
                    .iter_mut()
                    .zip(scratch.tooltip_requests.drain(..))
                {
                    *slot = tooltip;
                }
                patched = true;
            }
        }
        scratch.clear();
        self.isolated_scratch = Some(scratch);
        if !resized && !patched {
            // The layer holds the new content, but the walk's listeners do not
            // match it: let the ancestors rebuild around it.
            crate::render_stats::count("isolated view: fell back (structure changed)");
            self.invalidator.set_phase(phase);
            return false;
        }

        if resized {
            // Remember the measured height now, so the ancestors lay out with it
            // in this frame. Left to the ordinary path, they would use the old
            // height, notice the difference and draw a second frame.
            if let Some(height) = measured {
                self.invalidator.set_phase(DrawPhase::Prepaint);
                crate::view::remember_view_height(&global_id, height, self);
            }
            crate::render_stats::count("isolated view: fell back (height changed)");
            self.invalidator.set_phase(phase);
            return false;
        }

        // The view's stored state must describe what it reads now.
        self.invalidator.set_phase(DrawPhase::Prepaint);
        crate::view::refresh_view_dependencies(&global_id, accessed.clone(), self);
        self.invalidator.set_phase(phase);

        if let Some(record) = self.isolated_views.get_mut(&id) {
            record.accessed = accessed;
        }
        self.isolated_fresh.insert(id);
        self.dirty_views.remove(&id);
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AnyView, Context, Entity, IntoElement, Render, StyleRefinement, TestAppContext, Window,
        blue, canvas, div, fill, prelude::*, px, size,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    /// Counters the views bump so the tests can see who rendered and who painted.
    #[derive(Default)]
    struct Counts {
        mid_renders: Cell<usize>,
        leaf_renders: Cell<usize>,
        leaf_paints: Cell<usize>,
        /// The value the leaf last painted.
        painted: Cell<u32>,
    }

    struct Leaf {
        value: u32,
        counts: Rc<Counts>,
    }

    impl Render for Leaf {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.counts.leaf_renders.set(self.counts.leaf_renders.get() + 1);
            let value = self.value;
            let counts = self.counts.clone();
            div().w_full().h(px(20.)).bg(crate::red().opacity(0.3)).child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        counts.leaf_paints.set(counts.leaf_paints.get() + 1);
                        counts.painted.set(value);
                        window.paint_quad(fill(bounds, blue()));
                    },
                )
                .size_full(),
            )
        }
    }

    struct Mid {
        leaf: Entity<Leaf>,
        isolated: bool,
        auto_height: bool,
        counts: Rc<Counts>,
    }

    impl Render for Mid {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.counts.mid_renders.set(self.counts.mid_renders.get() + 1);
            let leaf = AnyView::from(self.leaf.clone());
            let leaf = if self.auto_height {
                leaf.cached_auto_height(StyleRefinement::default().w(px(40.)))
            } else {
                leaf.cached(StyleRefinement::default().w(px(40.)).h(px(20.)))
            };
            div()
                .size_full()
                .child(canvas(|_, _, _| (), |bounds, _, window, _| window.paint_quad(fill(bounds, crate::red().opacity(0.5)))).absolute().top_0().left_0().w(px(100.)).h(px(100.)))
                .child(if self.isolated { leaf.isolated() } else { leaf })
        }
    }

    struct Root {
        mid: Entity<Mid>,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                AnyView::from(self.mid.clone())
                    .cached(StyleRefinement::default().w(px(100.)).h(px(100.))),
            )
        }
    }

    fn tree(
        cx: &mut TestAppContext,
        isolated: bool,
    ) -> (crate::AnyWindowHandle, Entity<Leaf>, Rc<Counts>) {
        tree_with(cx, isolated, false)
    }

    fn tree_with(
        cx: &mut TestAppContext,
        isolated: bool,
        auto_height: bool,
    ) -> (crate::AnyWindowHandle, Entity<Leaf>, Rc<Counts>) {
        let counts = Rc::new(Counts::default());
        let leaf = cx.update(|cx| {
            cx.new(|_| Leaf {
                value: 0,
                counts: counts.clone(),
            })
        });
        let mid = cx.update(|cx| {
            cx.new(|_| Mid {
                leaf: leaf.clone(),
                isolated,
                auto_height,
                counts: counts.clone(),
            })
        });
        let window = cx.open_window(size(px(400.), px(300.)), move |_, _| Root { mid });
        cx.run_until_parked();
        let window: crate::AnyWindowHandle = window.into();
        // Quiet frames so every cached view has settled into its reuse path.
        for _ in 0..6 {
            window.update(cx, |_, window, _| window.refresh_buffers()).unwrap();
            cx.run_until_parked();
        }
        (window, leaf, counts)
    }

    fn set_value(cx: &mut TestAppContext, leaf: &Entity<Leaf>, value: u32) {
        leaf.update(cx, |leaf, cx| {
            leaf.value = value;
            cx.notify();
        });
        cx.run_until_parked();
    }

    /// The control: without isolation a notify rebuilds the whole chain above.
    #[gpui::test]
    fn an_ordinary_cached_view_rebuilds_its_parent(cx: &mut TestAppContext) {
        let (_window, leaf, counts) = tree(cx, false);
        let mid_before = counts.mid_renders.get();
        set_value(cx, &leaf, 1);
        assert!(counts.mid_renders.get() > mid_before);
        assert_eq!(counts.painted.get(), 1);
    }

    /// The point: an isolated view refreshes by itself.
    #[gpui::test]
    fn an_isolated_view_refreshes_without_rebuilding_its_ancestors(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        let (_window, leaf, counts) = tree(cx, true);
        let (mid, renders, paints) = (
            counts.mid_renders.get(),
            counts.leaf_renders.get(),
            counts.leaf_paints.get(),
        );

        for value in 1..=5 {
            set_value(cx, &leaf, value);
            assert_eq!(
                counts.mid_renders.get(),
                mid,
                "value {value}: an ancestor rendered"
            );
            assert_eq!(
                counts.painted.get(),
                value,
                "value {value}: the new content never reached the layer"
            );
        }
        assert_eq!(counts.leaf_renders.get(), renders + 5, "one render per change");
        assert_eq!(counts.leaf_paints.get(), paints + 5, "one paint per change");
    }

    /// A frame with nothing invalidated afterwards must not redo the work, and
    /// the content must stay what was last drawn.
    #[gpui::test]
    fn a_quiet_frame_after_an_isolated_refresh_replays(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        let (window, leaf, counts) = tree(cx, true);
        set_value(cx, &leaf, 7);
        let (renders, paints, mid) = (
            counts.leaf_renders.get(),
            counts.leaf_paints.get(),
            counts.mid_renders.get(),
        );
        for _ in 0..3 {
            window.update(cx, |_, window, _| window.refresh_buffers()).unwrap();
            cx.run_until_parked();
        }
        assert_eq!(counts.leaf_renders.get(), renders);
        assert_eq!(counts.leaf_paints.get(), paints);
        assert_eq!(counts.mid_renders.get(), mid);
        assert_eq!(counts.painted.get(), 7);
    }

    /// An ancestor that does rebuild (here, notified directly) must still show
    /// the isolated view's latest content, not the content from when it last
    /// walked it.
    #[gpui::test]
    fn an_ancestor_rebuild_keeps_the_isolated_content(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        let (window, leaf, counts) = tree(cx, true);
        set_value(cx, &leaf, 3);
        window.update(cx, |_, window, _| window.refresh()).unwrap();
        cx.run_until_parked();
        assert_eq!(counts.painted.get(), 3);
        set_value(cx, &leaf, 4);
        assert_eq!(counts.painted.get(), 4);
    }

    /// The overlay case: the view's height comes from its content
    /// (`cached_auto_height`), measured on the first inline render and
    /// remembered after.
    #[gpui::test]
    fn an_auto_height_isolated_view_refreshes_in_place(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        let (_window, leaf, counts) = tree_with(cx, true, true);
        // The first change finds the view still rendered inline (it had no height to
        // cache against yet) and goes the ordinary way; from then on it is a boundary.
        set_value(cx, &leaf, 100);
        let mid = counts.mid_renders.get();
        for value in 1..=3 {
            set_value(cx, &leaf, value);
            assert_eq!(counts.painted.get(), value);
        }
        assert_eq!(counts.mid_renders.get(), mid, "an ancestor rendered");
    }


    /// A view nested in an isolated one, with a reconciled row in a layer.
    struct Inner {
        renders: Rc<Cell<usize>>,
    }

    impl Render for Inner {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div().size_full().bg(crate::green())
        }
    }

    struct Outer {
        value: u32,
        inner: Entity<Inner>,
        row_builds: Rc<Cell<usize>>,
    }

    impl Render for Outer {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let builds = self.row_builds.clone();
            div()
                .w_full()
                .h(px(40.))
                .child(div().w(px(10.)).h(px(10.)).bg(if self.value % 2 == 0 {
                    crate::red()
                } else {
                    blue()
                }))
                .child(
                    AnyView::from(self.inner.clone())
                        .cached(StyleRefinement::default().w(px(20.)).h(px(10.))),
                )
                .child(
                    div().id("rows").layer().w(px(30.)).h(px(10.)).child(
                        // Static: reconciled across rebuilds of `Outer`.
                        div()
                            .on_frame(move |_, _, _| builds.set(builds.get() + 1))
                            .size_full()
                            .bg(crate::yellow()),
                    ),
                )
        }
    }

    struct OuterRoot {
        outer: Entity<Outer>,
    }

    impl Render for OuterRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                AnyView::from(self.outer.clone())
                    .cached(StyleRefinement::default().w(px(100.)).h(px(40.)))
                    .isolated(),
            )
        }
    }

    /// Re-rendering an isolated view in place composites what is cached
    /// inside it, as an ordinary rebuild does, instead of rebuilding it.
    #[gpui::test]
    fn an_isolated_rerender_composites_what_is_cached_inside_it(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        let renders = Rc::new(Cell::new(0));
        let row_builds = Rc::new(Cell::new(0));
        let inner = cx.update(|cx| {
            cx.new(|_| Inner {
                renders: renders.clone(),
            })
        });
        let outer = cx.update(|cx| {
            cx.new(|_| Outer {
                value: 0,
                inner,
                row_builds: row_builds.clone(),
            })
        });
        let window = cx.open_window(size(px(400.), px(300.)), {
            let outer = outer.clone();
            move |_, _| OuterRoot { outer }
        });
        cx.run_until_parked();
        let window: crate::AnyWindowHandle = window.into();
        // The first notify moves the view from inline rendering to its boundary.
        for value in 1..=2 {
            outer.update(cx, |outer, cx| {
                outer.value = value;
                cx.notify();
            });
            cx.run_until_parked();
        }
        for _ in 0..3 {
            window.update(cx, |_, window, _| window.refresh_buffers()).unwrap();
            cx.run_until_parked();
        }
        let _ordering = crate::render_stats::exclusive();
        crate::render_stats::set_force_enabled(true);
        let (before, builds_before) = (renders.get(), row_builds.get());
        crate::render_stats::reset();
        outer.update(cx, |outer, cx| {
            outer.value = 3;
            cx.notify();
        });
        cx.run_until_parked();
        let counters = crate::render_stats::snapshot().counters;
        crate::render_stats::set_force_enabled(false);
        assert_eq!(
            counters.get("isolated view: re-rendered in place").copied(),
            Some(1),
            "setup: the view re-renders in place"
        );
        assert_eq!(renders.get(), before, "the cached view inside was rendered again");
        assert_eq!(
            counters.get("instance: rebuilt").copied().unwrap_or(0),
            0,
            "the reconciled row inside was rebuilt"
        );
        // The walk that follows still replays the row's frame effect once.
        assert_eq!(row_builds.get(), builds_before + 1);
        // And what is drawn is still all there.
        let report = window
            .update(cx, |_, window, _| window.debug_layer_report())
            .unwrap();
        assert!(
            report.matches("q").count() >= 3,
            "the composited content is missing:\n{report}"
        );
    }

    struct NestedLeaf {
        value: u32,
    }

    impl Render for NestedLeaf {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let value = self.value;
            div()
                .w_full()
                .h(px(40.))
                .bg(crate::red().opacity(0.3))
                .child(
                    div().id("inner").layer_keyed(0u64).w(px(30.)).h(px(20.)).child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, _| {
                                let _ = value;
                                window.paint_quad(fill(bounds, blue()));
                            },
                        )
                        .size_full(),
                    ),
                )
        }
    }

    struct NestedMid {
        leaf: Entity<NestedLeaf>,
    }

    impl Render for NestedMid {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(
                    canvas(
                        |_, _, _| (),
                        |bounds, _, window, _| {
                            window.paint_quad(fill(bounds, crate::green().opacity(0.85)))
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(100.))
                    .h(px(100.)),
                )
                .child(
                    AnyView::from(self.leaf.clone())
                        .cached(StyleRefinement::default().w(px(40.)).h(px(40.)))
                        .isolated(),
                )
        }
    }

    struct NestedRoot {
        mid: Entity<NestedMid>,
    }

    impl Render for NestedRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                AnyView::from(self.mid.clone())
                    .cached(StyleRefinement::default().w(px(100.)).h(px(100.))),
            )
        }
    }

    fn dump_spans(cx: &mut TestAppContext, window: crate::AnyWindowHandle, label: &str) {
        window
            .update(cx, |_, window, _| {
                eprintln!("== {label}");
                let mut ids: Vec<(crate::LayerKey, u32)> =
                    window.layers.iter().map(|(k, l)| (*k, l.id.0)).collect();
                ids.sort_by_key(|(_, id)| *id);
                for s in &window.rendered_frame.scene.layer_slab_spans {
                    let id = ids.iter().find(|(k, _)| *k == s.key).map(|(_, i)| *i);
                    eprintln!("  span layer={id:?} token={}", s.content_token);
                }
                for (k, id) in &ids {
                    let l = &window.layers[k];
                    let items: Vec<String> = l.items.iter().map(|i| match i {
                        crate::layer::LayerItem::Nested(n) => format!("nested({:?})", window.layers.get(n).map(|l| l.id.0)),
                        crate::layer::LayerItem::Primitive(p) => match p {
                            crate::scene::Primitive::Quad(q) => format!("quad(o={:?},a={})", q.order, q.background.solid.a),
                            _ => "prim".into(),
                        },
                    }).collect();
                    eprintln!("  layer {id} tex={} items={:?}", l.texture_retained, items);
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn nested_layer_inside_isolated(cx: &mut TestAppContext) {
        let leaf = cx.update(|cx| cx.new(|_| NestedLeaf { value: 0 }));
        let mid = cx.update(|cx| cx.new(|_| NestedMid { leaf: leaf.clone() }));
        let window = cx.open_window(size(px(400.), px(300.)), move |_, _| NestedRoot { mid });
        cx.run_until_parked();
        let window: crate::AnyWindowHandle = window.into();
        for _ in 0..6 {
            window.update(cx, |_, w, _| w.refresh_buffers()).unwrap();
            cx.run_until_parked();
        }
        dump_spans(cx, window, "settled");
        leaf.update(cx, |l, cx| { l.value = 1; cx.notify(); });
        cx.run_until_parked();
        dump_spans(cx, window, "after isolated update");
        leaf.update(cx, |l, cx| { l.value = 2; cx.notify(); });
        cx.run_until_parked();
        dump_spans(cx, window, "after isolated update 2");
    }

    struct Sec {
        value: u32,
        quads: u32,
    }

    impl Render for Sec {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (value, quads) = (self.value, self.quads);
            div().w_full().h(px(30.)).bg(crate::red().opacity(0.3)).child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let _ = value;
                        for i in 0..quads {
                            window.paint_quad(fill(
                                crate::Bounds::new(
                                    crate::point(bounds.origin.x + px(i as f32 * 0.2), bounds.origin.y),
                                    size(px(0.1), px(5.)),
                                ),
                                blue(),
                            ));
                        }
                    },
                )
                .size_full(),
            )
        }
    }

    struct Panel {
        secs: Vec<Entity<Sec>>,
    }

    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let mut d = div()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .bg(crate::green().opacity(0.85));
            for s in &self.secs {
                d = d.child(
                    AnyView::from(s.clone())
                        .cached_auto_height(StyleRefinement::default().w_full().flex_shrink_0())
                        .isolated(),
                );
            }
            d
        }
    }

    struct PanelRoot {
        panel: Entity<Panel>,
    }

    impl Render for PanelRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                div().w(px(200.)).child(
                    AnyView::from(self.panel.clone())
                        .cached_auto_height(StyleRefinement::default().w_full().flex_shrink_0()),
                ),
            )
        }
    }

    #[gpui::test]
    fn panel_with_four_isolated_sections(cx: &mut TestAppContext) {
        let secs: Vec<Entity<Sec>> = [5u32, 5, 5, 400]
            .into_iter()
            .map(|quads| cx.update(|cx| cx.new(|_| Sec { value: 0, quads })))
            .collect();
        let panel = cx.update(|cx| cx.new(|_| Panel { secs: secs.clone() }));
        let window = cx.open_window(size(px(400.), px(300.)), move |_, _| PanelRoot { panel });
        cx.run_until_parked();
        let window: crate::AnyWindowHandle = window.into();
        for _ in 0..6 {
            window.update(cx, |_, w, _| w.refresh_buffers()).unwrap();
            cx.run_until_parked();
        }
        dump_spans(cx, window, "settled");
        for round in 1..=4 {
            secs[0].update(cx, |s, cx| { s.value = round; cx.notify(); });
            cx.run_until_parked();
            dump_spans(cx, window, &format!("round {round}: notified section 0"));
            if round % 2 == 0 {
                secs[3].update(cx, |s, cx| { s.value = round; cx.notify(); });
                cx.run_until_parked();
                dump_spans(cx, window, &format!("round {round}: notified section 3"));
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Window {
    /// A readable dump of the retained layers and the frame's slab spans, for
    /// tests that need to see how a real view tree was layered: which layers
    /// exist, how they nest, which are texture-backed, the local draw orders of
    /// their items, and the order the spans reach the renderer in.
    #[doc(hidden)]
    pub fn debug_layer_report(&self) -> String {
        use std::fmt::Write as _;
        let mut ids: Vec<(LayerKey, u32)> = self.layers.iter().map(|(k, l)| (*k, l.id.0)).collect();
        ids.sort_by_key(|(_, id)| *id);
        let id_of = |key: &LayerKey| self.layers.get(key).map(|l| l.id.0);
        let mut out = String::new();
        for s in &self.rendered_frame.scene.layer_slab_spans {
            let _ = writeln!(
                out,
                "  span layer={:?} token={}",
                id_of(&s.key),
                s.content_token,
            );
        }
        let _ = writeln!(
            out,
            "  legacy: quads={} mono={} poly={} surfaces={}",
            self.rendered_frame.scene.quads.len(),
            self.rendered_frame.scene.monochrome_sprites.len(),
            self.rendered_frame.scene.polychrome_sprites.len(),
            self.rendered_frame.scene.surfaces.len(),
        );
        for (key, id) in &ids {
            let layer = &self.layers[key];
            let items: Vec<String> = layer
                .items
                .iter()
                .map(|item| match item {
                    LayerItem::Nested(n) => format!("nested({:?})", id_of(n)),
                    LayerItem::Primitive(p) => match p {
                        crate::scene::Primitive::Quad(q) => {
                            format!("q{}a{:.2}", q.order, q.background.solid.a)
                        }
                        crate::scene::Primitive::MonochromeSprite(s) => format!("m{}", s.order),
                        crate::scene::Primitive::Shadow(s) => format!("sh{}", s.order),
                        _ => "p".to_string(),
                    },
                })
                .collect();
            let _ = writeln!(
                out,
                "  layer {id} bounds={:?} tex={} needs={:?} opacity={} items({})={}",
                layer.cache_key.bounds,
                layer.texture_retained,
                layer.needs,
                layer.cache_key.opacity,
                items.len(),
                items.join(" ")
            );
        }
        out
    }
}
