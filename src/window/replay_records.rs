//! Where each replayable piece of output sits in a frame.
//!
//! Cached views, retained layers and reconciled element instances replay by
//! copying ranges of last frame's per-frame arrays. Those ranges are absolute
//! offsets, so they are only meaningful for the frame they were recorded in.
//! They therefore belong to the frame, not to the view, layer or instance: when
//! an enclosing range is replayed, what is nested in it is never visited, and
//! only the frame can move those records along with the output it copied.
//! Keeping the ranges on their owners left every nested one with offsets from an
//! older frame, which rebuilt it (out of bounds) or replayed the wrong hitboxes
//! and listeners (in bounds).
//!
//! A range that no frame carried over, because its owner was not drawn last
//! frame, is gone: its listeners were dropped with that frame. Those owners
//! rebuild.

use super::*;

/// What a record belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RecordKey {
    /// A cached view, by the hash of its element id path (the key of the
    /// layer it records into): replaying a subtree visits every owner nested
    /// in it, so keys are hashed and copied as words, never as paths.
    View(LayerKey),
    Layer(LayerKey),
    Instance(LayerKey, InstanceKey),
}

/// Where one owner's output sits in the frame that holds this record.
#[derive(Clone, Default)]
struct Record {
    /// For a layer: what its subtree's prepaint produced, from the layer
    /// div's own dispatch node on.
    prepaint: Option<Range<PrepaintStateIndex>>,
    /// Whether `prepaint` ran this frame rather than being carried over by an
    /// enclosing replay.
    fresh: bool,
    /// `None` until painted or replayed in this frame.
    paint: Option<PaintRecord>,
}

#[derive(Clone)]
pub(crate) struct PaintRecord {
    pub(crate) range: Range<PaintIndex>,
    /// Whether `range` also names the scene primitives. A record moved by an
    /// enclosing replay does not: the replay composites layers, so nested
    /// primitives have no known position in the scene arrays.
    pub(crate) has_scene: bool,
}

/// The ranges of last frame that replay a cached view.
pub(crate) struct ViewRecord {
    pub(crate) prepaint_range: Range<PrepaintStateIndex>,
    pub(crate) paint: Option<PaintRecord>,
}

#[derive(Default)]
pub(crate) struct ReplayRecords {
    by_key: FxHashMap<RecordKey, Record>,
    /// Owners in the order their prepaint finished, so what is nested in a
    /// prepaint range is a slice of this.
    prepaint_order: Vec<RecordKey>,
    /// The same for paint.
    paint_order: Vec<RecordKey>,
}

impl ReplayRecords {
    pub(crate) fn clear(&mut self) {
        self.by_key.clear();
        self.prepaint_order.clear();
        self.paint_order.clear();
    }

    pub(crate) fn prepaint_len(&self) -> usize {
        self.prepaint_order.len()
    }

    pub(crate) fn paint_len(&self) -> usize {
        self.paint_order.len()
    }

    pub(crate) fn truncate_prepaint(&mut self, len: usize) {
        let len = len.min(self.prepaint_order.len());
        for key in self.prepaint_order.drain(len..) {
            self.by_key.remove(&key);
        }
    }

    fn set_prepaint(&mut self, key: RecordKey, range: Range<PrepaintStateIndex>) {
        self.prepaint_order.push(key);
        self.by_key.insert(
            key,
            Record {
                prepaint: Some(range),
                fresh: true,
                paint: None,
            },
        );
    }

    fn set_paint(&mut self, key: RecordKey, paint: PaintRecord) {
        self.paint_order.push(key);
        self.by_key.entry(key).or_default().paint = Some(paint);
    }

    /// Carry the records of everything inside `source` (a prepaint range of
    /// `previous`) over to this frame, where that range now starts at `target`.
    pub(crate) fn replay_prepaint(
        &mut self,
        previous: &ReplayRecords,
        source: &Range<PrepaintStateIndex>,
        target: &PrepaintStateIndex,
    ) {
        let Some(keys) = previous
            .prepaint_order
            .get(source.start.replay_records_index..source.end.replay_records_index)
        else {
            return;
        };
        // All pushed, also those whose record is dropped below: the indices
        // of the records around them count every entry.
        self.prepaint_order.extend_from_slice(keys);
        for key in keys {
            let Some(range) = previous
                .by_key
                .get(key)
                .and_then(|record| record.prepaint.as_ref())
            else {
                continue;
            };
            if !source.start.precedes(&range.start) || !range.end.precedes(&source.end) {
                continue;
            }
            self.by_key.insert(
                *key,
                Record {
                    prepaint: Some(
                        range.start.moved(&source.start, target)
                            ..range.end.moved(&source.start, target),
                    ),
                    fresh: false,
                    paint: None,
                },
            );
        }
    }

    /// The paint half of [`Self::replay_prepaint`].
    pub(crate) fn replay_paint(
        &mut self,
        previous: &ReplayRecords,
        source: &Range<PaintIndex>,
        target: &PaintIndex,
    ) {
        let Some(keys) = previous
            .paint_order
            .get(source.start.replay_records_index..source.end.replay_records_index)
        else {
            return;
        };
        self.paint_order.extend_from_slice(keys);
        for key in keys {
            let Some(paint) = previous
                .by_key
                .get(key)
                .and_then(|record| record.paint.as_ref())
            else {
                continue;
            };
            let range = &paint.range;
            if !source.start.precedes(&range.start) || !range.end.precedes(&source.end) {
                continue;
            }
            self.by_key.entry(*key).or_default().paint = Some(PaintRecord {
                range: range.start.moved(&source.start, target)
                    ..range.end.moved(&source.start, target),
                has_scene: false,
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn paint_range_mut(&mut self, key: &RecordKey) -> Option<&mut Range<PaintIndex>> {
        self.by_key
            .get_mut(key)
            .and_then(|record| record.paint.as_mut())
            .map(|paint| &mut paint.range)
    }
}

impl PrepaintStateIndex {
    /// Whether no offset in `self` lies past the matching offset in `other`.
    fn precedes(&self, other: &Self) -> bool {
        self.hitboxes_index <= other.hitboxes_index
            && self.effects_index <= other.effects_index
            && self.tooltips_index <= other.tooltips_index
            && self.deferred_draws_index <= other.deferred_draws_index
            && self.dispatch_tree_index <= other.dispatch_tree_index
            && self.accessed_element_states_index <= other.accessed_element_states_index
            && self.replay_records_index <= other.replay_records_index
            && self.line_layout_index.lines_index <= other.line_layout_index.lines_index
            && self.line_layout_index.wrapped_lines_index
                <= other.line_layout_index.wrapped_lines_index
    }

    /// `self`, an offset at or after `from`, as it reads once the content that
    /// started at `from` starts at `to`.
    fn moved(&self, from: &Self, to: &Self) -> Self {
        let shift = |index: usize, from: usize, to: usize| to + (index - from);
        let mut moved = self.clone();
        moved.hitboxes_index = shift(self.hitboxes_index, from.hitboxes_index, to.hitboxes_index);
        moved.effects_index = shift(self.effects_index, from.effects_index, to.effects_index);
        moved.tooltips_index = shift(self.tooltips_index, from.tooltips_index, to.tooltips_index);
        moved.deferred_draws_index = shift(
            self.deferred_draws_index,
            from.deferred_draws_index,
            to.deferred_draws_index,
        );
        moved.dispatch_tree_index = shift(
            self.dispatch_tree_index,
            from.dispatch_tree_index,
            to.dispatch_tree_index,
        );
        moved.accessed_element_states_index = shift(
            self.accessed_element_states_index,
            from.accessed_element_states_index,
            to.accessed_element_states_index,
        );
        moved.replay_records_index = shift(
            self.replay_records_index,
            from.replay_records_index,
            to.replay_records_index,
        );
        moved.line_layout_index.lines_index = shift(
            self.line_layout_index.lines_index,
            from.line_layout_index.lines_index,
            to.line_layout_index.lines_index,
        );
        moved.line_layout_index.wrapped_lines_index = shift(
            self.line_layout_index.wrapped_lines_index,
            from.line_layout_index.wrapped_lines_index,
            to.line_layout_index.wrapped_lines_index,
        );
        moved
    }
}

impl PaintIndex {
    /// Like [`PrepaintStateIndex::precedes`], leaving out the scene offset,
    /// which a replay does not carry over.
    fn precedes(&self, other: &Self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        {
            if self.debug_bounds_index > other.debug_bounds_index {
                return false;
            }
        }
        self.accessible_controls_index <= other.accessible_controls_index
            && self.mouse_listeners_index <= other.mouse_listeners_index
            && self.input_handlers_index <= other.input_handlers_index
            && self.cursor_styles_index <= other.cursor_styles_index
            && self.accessed_element_states_index <= other.accessed_element_states_index
            && self.tab_handle_index <= other.tab_handle_index
            && self.replay_records_index <= other.replay_records_index
            && self.line_layout_index.lines_index <= other.line_layout_index.lines_index
            && self.line_layout_index.wrapped_lines_index
                <= other.line_layout_index.wrapped_lines_index
    }

    fn moved(&self, from: &Self, to: &Self) -> Self {
        let shift = |index: usize, from: usize, to: usize| to + (index - from);
        let mut moved = self.clone();
        moved.scene_index = to.scene_index;
        #[cfg(any(test, feature = "test-support"))]
        {
            moved.debug_bounds_index = shift(
                self.debug_bounds_index,
                from.debug_bounds_index,
                to.debug_bounds_index,
            );
        }
        moved.accessible_controls_index = shift(
            self.accessible_controls_index,
            from.accessible_controls_index,
            to.accessible_controls_index,
        );
        moved.mouse_listeners_index = shift(
            self.mouse_listeners_index,
            from.mouse_listeners_index,
            to.mouse_listeners_index,
        );
        moved.input_handlers_index = shift(
            self.input_handlers_index,
            from.input_handlers_index,
            to.input_handlers_index,
        );
        moved.cursor_styles_index = shift(
            self.cursor_styles_index,
            from.cursor_styles_index,
            to.cursor_styles_index,
        );
        moved.accessed_element_states_index = shift(
            self.accessed_element_states_index,
            from.accessed_element_states_index,
            to.accessed_element_states_index,
        );
        moved.tab_handle_index = shift(
            self.tab_handle_index,
            from.tab_handle_index,
            to.tab_handle_index,
        );
        moved.replay_records_index = shift(
            self.replay_records_index,
            from.replay_records_index,
            to.replay_records_index,
        );
        moved.line_layout_index.lines_index = shift(
            self.line_layout_index.lines_index,
            from.line_layout_index.lines_index,
            to.line_layout_index.lines_index,
        );
        moved.line_layout_index.wrapped_lines_index = shift(
            self.line_layout_index.wrapped_lines_index,
            from.line_layout_index.wrapped_lines_index,
            to.line_layout_index.wrapped_lines_index,
        );
        moved
    }
}

impl Window {
    /// The ranges of last frame that replay the cached view `id`, or `None` when
    /// it has to rebuild.
    pub(crate) fn view_record(&self, id: &GlobalElementId) -> Option<ViewRecord> {
        // Also inside an in-place re-render of an isolated view: what is
        // carried into its scratch frame goes back into this frame when the
        // re-render patches the walk's records (`window/isolated.rs`).
        let key = LayerKey::from_global_element_id(id);
        let record = self
            .rendered_frame
            .replay_records
            .by_key
            .get(&RecordKey::View(key))?;
        let paint = record.paint.as_ref()?;
        // Without a scene range the retained layer is the only source of the
        // view's primitives.
        if !paint.has_scene
            && !(crate::layer::layers_enabled()
                && self
                    .layers
                    .get(&key)
                    .is_some_and(|layer| layer.has_content()))
        {
            return None;
        }
        Some(ViewRecord {
            prepaint_range: record.prepaint.clone()?,
            paint: Some(paint.clone()),
        })
    }

    /// Where last frame holds the output of the cached view whose layer is
    /// `key`, read even during an in-place re-render (which patches it).
    pub(crate) fn rendered_view_ranges(
        &self,
        key: LayerKey,
    ) -> Option<(Range<PrepaintStateIndex>, Range<PaintIndex>)> {
        let record = self
            .rendered_frame
            .replay_records
            .by_key
            .get(&RecordKey::View(key))?;
        Some((
            record.prepaint.clone()?,
            record.paint.as_ref()?.range.clone(),
        ))
    }

    /// Record where a cached view's prepaint output went this frame. Called
    /// after what is nested in it recorded its own.
    pub(crate) fn record_view_prepaint(
        &mut self,
        id: &GlobalElementId,
        range: Range<PrepaintStateIndex>,
    ) {
        self.next_frame
            .replay_records
            .set_prepaint(RecordKey::View(LayerKey::from_global_element_id(id)), range);
    }

    /// The paint half of [`Self::record_view_prepaint`].
    pub(crate) fn record_view_paint(&mut self, id: &GlobalElementId, range: Range<PaintIndex>) {
        self.next_frame.replay_records.set_paint(
            RecordKey::View(LayerKey::from_global_element_id(id)),
            PaintRecord {
                range,
                has_scene: true,
            },
        );
    }

    /// What layer `key` registered besides primitives, as a range of last
    /// frame. `None` when last frame did not draw it, and it has to re-record.
    pub(crate) fn layer_paint_range(&self, key: LayerKey) -> Option<Range<PaintIndex>> {
        let record = self
            .rendered_frame
            .replay_records
            .by_key
            .get(&RecordKey::Layer(key))?;
        Some(record.paint.as_ref()?.range.clone())
    }

    pub(crate) fn record_layer_paint(&mut self, key: LayerKey, range: Range<PaintIndex>) {
        self.next_frame.replay_records.set_paint(
            RecordKey::Layer(key),
            PaintRecord {
                range,
                has_scene: true,
            },
        );
    }

    /// Record what a `.layer()` subtree's prepaint produced this frame.
    pub(crate) fn record_layer_prepaint(
        &mut self,
        key: LayerKey,
        range: Range<PrepaintStateIndex>,
    ) {
        self.next_frame
            .replay_records
            .set_prepaint(RecordKey::Layer(key), range);
    }

    /// Before layer `key` replays last frame's paint over a prepaint that ran
    /// this frame: give the new hitboxes the ids the replayed listeners and
    /// cursor styles were registered with, and the new dispatch nodes the key
    /// context and listeners that paint put on the old ones.
    ///
    /// Without it a composited layer ignored clicks (its listeners checked
    /// hitbox ids no longer in the frame) until something re-recorded it, and
    /// lost its key and action listeners. Pairs by position and only when the
    /// counts agree, which they do whenever compositing is valid at all. Costs
    /// one pass over what this layer's prepaint just produced.
    pub(crate) fn adopt_layer_prepaint(&mut self, key: LayerKey) {
        let record = RecordKey::Layer(key);
        let Some(new) = self
            .next_frame
            .replay_records
            .by_key
            .get(&record)
            .filter(|record| record.fresh)
            .and_then(|record| record.prepaint.clone())
        else {
            return;
        };
        let Some(old) = self
            .rendered_frame
            .replay_records
            .by_key
            .get(&record)
            .and_then(|record| record.prepaint.clone())
        else {
            return;
        };

        let new_hitboxes = new.start.hitboxes_index..new.end.hitboxes_index;
        let old_hitboxes = old.start.hitboxes_index..old.end.hitboxes_index;
        if new_hitboxes.len() == old_hitboxes.len()
            && new_hitboxes.end <= self.next_frame.hitboxes.len()
            && old_hitboxes.end <= self.rendered_frame.hitboxes.len()
        {
            for (new_index, old_index) in new_hitboxes.zip(old_hitboxes) {
                let old_id = self.rendered_frame.hitboxes[old_index].id;
                let hitbox = &mut self.next_frame.hitboxes[new_index];
                if hitbox.id != old_id {
                    for id in &mut self.mouse_hit_test.ids {
                        if *id == hitbox.id {
                            *id = old_id;
                        }
                    }
                    hitbox.id = old_id;
                }
            }
        }

        self.next_frame.dispatch_tree.adopt_paint_listeners(
            new.start.dispatch_tree_index..new.end.dispatch_tree_index,
            &mut self.rendered_frame.dispatch_tree,
            old.start.dispatch_tree_index..old.end.dispatch_tree_index,
        );
    }

    /// The ranges of last frame that replay a reconciled element instance.
    pub(crate) fn instance_ranges(
        &self,
        layer: LayerKey,
        instance: InstanceKey,
    ) -> Option<(Range<PrepaintStateIndex>, Range<PaintIndex>)> {
        // Also inside an isolated re-render; see `Self::view_record`.
        let record = self
            .rendered_frame
            .replay_records
            .by_key
            .get(&RecordKey::Instance(layer, instance))?;
        Some((
            record.prepaint.clone()?,
            record.paint.as_ref()?.range.clone(),
        ))
    }

    pub(crate) fn record_instance_prepaint(
        &mut self,
        layer: LayerKey,
        instance: InstanceKey,
        range: Range<PrepaintStateIndex>,
    ) {
        self.next_frame
            .replay_records
            .set_prepaint(RecordKey::Instance(layer, instance), range);
    }

    pub(crate) fn record_instance_paint(
        &mut self,
        layer: LayerKey,
        instance: InstanceKey,
        range: Range<PaintIndex>,
    ) {
        self.next_frame.replay_records.set_paint(
            RecordKey::Instance(layer, instance),
            PaintRecord {
                range,
                has_scene: true,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AnyView, Context, DispatchPhase, Entity, IntoElement, Modifiers, MouseButton,
        MouseDownEvent, Render, StyleRefinement, TestAppContext, VisualTestContext, Window, canvas,
        div, point, prelude::*, px, size,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    /// Sits above the panel; its hitbox and listener count moves everything
    /// recorded after it in the per-frame arrays.
    struct Above {
        buttons: usize,
    }

    impl Render for Above {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().children((0..self.buttons).map(|index| {
                div()
                    .id(("above", index))
                    .w(px(10.))
                    .h(px(2.))
                    .on_click(|_, _, _| {})
            }))
        }
    }

    struct Inner {
        renders: Rc<Cell<usize>>,
        clicks: Rc<Cell<usize>>,
    }

    impl Render for Inner {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            let clicks = self.clicks.clone();
            div()
                .id("inner")
                .size_full()
                .bg(crate::red().opacity(0.3))
                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                    clicks.set(clicks.get() + 1)
                })
                .child("inner")
        }
    }

    struct Outer {
        inner: Entity<Inner>,
    }

    impl Render for Outer {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                AnyView::from(self.inner.clone())
                    .cached(StyleRefinement::default().w(px(100.)).h(px(20.))),
            )
        }
    }

    struct Root {
        above: Entity<Above>,
        outer: Entity<Outer>,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    AnyView::from(self.above.clone())
                        .cached(StyleRefinement::default().w(px(100.)).h(px(40.))),
                )
                .child(
                    AnyView::from(self.outer.clone())
                        .cached(StyleRefinement::default().w(px(100.)).h(px(40.))),
                )
        }
    }

    /// A frame that replays the outer view leaves the inner one unvisited. When
    /// the outer view rebuilds after that, the inner one must still be replayed
    /// from where its output really is.
    #[gpui::test]
    fn a_nested_view_survives_its_ancestor_being_replayed(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        // Fewer entries above push the old offsets out of bounds; more leave
        // them in bounds but naming someone else's output.
        for (before, after) in [(8, 0), (0, 8)] {
            let renders = Rc::new(Cell::new(0));
            let clicks = Rc::new(Cell::new(0));
            let above = cx.update(|cx| cx.new(|_| Above { buttons: before }));
            let inner = cx.update(|cx| {
                cx.new(|_| Inner {
                    renders: renders.clone(),
                    clicks: clicks.clone(),
                })
            });
            let outer = cx.update(|cx| cx.new(|_| Outer { inner }));
            let window = cx.open_window(size(px(400.), px(300.)), {
                let above = above.clone();
                let outer = outer.clone();
                move |_, _| Root { above, outer }
            });
            cx.run_until_parked();
            let window: crate::AnyWindowHandle = window.into();
            for _ in 0..3 {
                window
                    .update(cx, |_, window, _| window.refresh_buffers())
                    .unwrap();
                cx.run_until_parked();
            }
            let settled = renders.get();

            above.update(cx, |above, cx| {
                above.buttons = after;
                cx.notify();
            });
            cx.run_until_parked();
            outer.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();

            assert_eq!(
                renders.get(),
                settled,
                "{before} -> {after}: the unchanged inner view was rendered again"
            );
            let mut visual = VisualTestContext::from_window(window, cx);
            visual.simulate_click(point(px(5.), px(45.)), Modifiers::default());
            visual.run_until_parked();
            assert_eq!(
                clicks.get(),
                1,
                "{before} -> {after}: the replayed view lost its listener"
            );
        }
    }

    /// A cached view holding a retained layer with one interactive child.
    struct Panel {
        keyed: bool,
        paints: Rc<Cell<usize>>,
        clicks: Rc<Cell<usize>>,
    }

    impl Render for Panel {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let paints = self.paints.clone();
            let clicks = self.clicks.clone();
            let layer = div().id("layer").w(px(100.)).h(px(20.));
            let layer = if self.keyed {
                layer.layer_keyed(0u64)
            } else {
                layer.layer()
            };
            let row = div().id("row").size_full().bg(crate::red().opacity(0.3));
            let row = if self.keyed {
                // Gated on its hitbox: a composited layer's replayed
                // listeners must still find the hitboxes they were made with.
                row.child(
                    canvas(
                        |bounds, window, _| {
                            window.insert_hitbox(bounds, crate::HitboxBehavior::Normal)
                        },
                        move |_, hitbox, window, _| {
                            paints.set(paints.get() + 1);
                            window.on_mouse_event(move |_: &MouseDownEvent, phase, window, _| {
                                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                                    clicks.set(clicks.get() + 1);
                                }
                            });
                        },
                    )
                    .size_full(),
                )
            } else {
                // A canvas has no `diff_key`, so it is left out where the row
                // is meant to be reconciled.
                row.on_mouse_down(MouseButton::Left, move |_, _, _| {
                    clicks.set(clicks.get() + 1)
                })
                .child("row")
            };
            div().size_full().child(layer.child(row))
        }
    }

    struct PanelRoot {
        above: Entity<Above>,
        panel: Entity<Panel>,
    }

    impl Render for PanelRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    AnyView::from(self.above.clone())
                        .cached(StyleRefinement::default().w(px(100.)).h(px(40.))),
                )
                .child(
                    AnyView::from(self.panel.clone())
                        .cached(StyleRefinement::default().w(px(100.)).h(px(40.))),
                )
        }
    }

    /// The address of the one reconciled row's `diff_key`, which only changes
    /// when the row is rebuilt.
    fn row_identity(cx: &mut TestAppContext, window: crate::AnyWindowHandle) -> Vec<usize> {
        window
            .update(cx, |_, window, _| {
                let mut rows: Vec<usize> = window
                    .layers
                    .values()
                    .flat_map(|layer| layer.instances.values())
                    .map(|instance| {
                        std::ptr::from_ref(instance.diff_key.as_ref()) as *const () as usize
                    })
                    .collect();
                rows.sort_unstable();
                rows
            })
            .unwrap()
    }

    /// Replays the panel without visiting what is in it, then rebuilds it, and
    /// checks that the nested layer (`keyed`) or element instance was carried.
    fn replay_then_rebuild_the_panel(cx: &mut TestAppContext, keyed: bool) {
        for (before, after) in [(8, 0), (0, 8)] {
            let paints = Rc::new(Cell::new(0));
            let clicks = Rc::new(Cell::new(0));
            let above = cx.update(|cx| cx.new(|_| Above { buttons: before }));
            let panel = cx.update(|cx| {
                cx.new(|_| Panel {
                    keyed,
                    paints: paints.clone(),
                    clicks: clicks.clone(),
                })
            });
            let window = cx.open_window(size(px(400.), px(300.)), {
                let above = above.clone();
                let panel = panel.clone();
                move |_, _| PanelRoot { above, panel }
            });
            cx.run_until_parked();
            let window: crate::AnyWindowHandle = window.into();
            for _ in 0..3 {
                window
                    .update(cx, |_, window, _| window.refresh_buffers())
                    .unwrap();
                cx.run_until_parked();
            }
            let painted = paints.get();
            let identity = row_identity(cx, window);

            above.update(cx, |above, cx| {
                above.buttons = after;
                cx.notify();
            });
            cx.run_until_parked();
            panel.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();

            if keyed {
                assert_eq!(
                    paints.get(),
                    painted,
                    "{before} -> {after}: the unchanged layer was recorded again"
                );
            } else {
                assert!(!identity.is_empty(), "the row must be reconciled");
                assert_eq!(
                    row_identity(cx, window),
                    identity,
                    "{before} -> {after}: the unchanged row was rebuilt"
                );
            }
            let mut visual = VisualTestContext::from_window(window, cx);
            visual.simulate_click(point(px(5.), px(45.)), Modifiers::default());
            visual.run_until_parked();
            assert_eq!(
                clicks.get(),
                1,
                "{before} -> {after}: the replayed listener is gone"
            );
        }
    }

    #[gpui::test]
    fn a_nested_layer_survives_its_view_being_replayed(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        replay_then_rebuild_the_panel(cx, true);
    }

    #[gpui::test]
    fn an_element_instance_survives_its_view_being_replayed(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() || !crate::instance::instances_enabled() {
            return;
        }
        replay_then_rebuild_the_panel(cx, false);
    }

    struct Growing {
        height: f32,
    }

    impl Render for Growing {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w_full()
                .h(px(self.height))
                .bg(crate::red().opacity(0.3))
        }
    }

    struct Holder {
        leaf: Entity<Growing>,
        renders: Rc<Cell<usize>>,
    }

    impl Render for Holder {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);
            div().size_full().child(
                AnyView::from(self.leaf.clone())
                    .cached_auto_height(StyleRefinement::default().w(px(40.)))
                    .isolated(),
            )
        }
    }

    struct HolderRoot {
        holder: Entity<Holder>,
    }

    impl Render for HolderRoot {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                AnyView::from(self.holder.clone())
                    .cached(StyleRefinement::default().w(px(100.)).h(px(200.))),
            )
        }
    }

    /// An isolated view that changes height needs its ancestors once, not twice.
    #[gpui::test]
    fn a_resized_isolated_view_lays_its_ancestors_out_once(cx: &mut TestAppContext) {
        if !crate::layer::layers_enabled() {
            return;
        }
        let renders = Rc::new(Cell::new(0));
        let leaf = cx.update(|cx| cx.new(|_| Growing { height: 20. }));
        let holder = cx.update(|cx| {
            cx.new(|_| Holder {
                leaf: leaf.clone(),
                renders: renders.clone(),
            })
        });
        let window = cx.open_window(size(px(400.), px(300.)), move |_, _| HolderRoot { holder });
        cx.run_until_parked();
        let window: crate::AnyWindowHandle = window.into();
        // The first notify moves the view from inline rendering to its boundary.
        leaf.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        for _ in 0..3 {
            window
                .update(cx, |_, window, _| window.refresh_buffers())
                .unwrap();
            cx.run_until_parked();
        }
        let settled = renders.get();

        leaf.update(cx, |leaf, cx| {
            leaf.height = 30.;
            cx.notify();
        });
        cx.run_until_parked();

        assert_eq!(renders.get(), settled + 1);
    }
}
