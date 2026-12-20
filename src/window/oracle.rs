//! Frame-equivalence oracle, random stress and cost budgets for retained
//! rendering.
//!
//! Two windows are built from the same model and driven through the same
//! operations. `live` draws the way the editor does: cached views, layers,
//! element instances and isolated views replay what they can. `truth` is
//! drawn from scratch after every operation. Then the two frames must agree on
//! what is painted (and in which order where things overlap), what each
//! primitive is clipped to, the hitboxes and what a pointer hits, listeners
//! (proven by sending the same clicks and keys to both), cursor styles, focus
//! order and scroll positions. With a GPU adapter the pixels are compared too.
//!
//! Stress runs are seeded. A failure prints the seed and the operations so far;
//! `WGPUI_STRESS_SEED=<n>` replays one seed, `WGPUI_STRESS_SEEDS` and
//! `WGPUI_STRESS_STEPS` size a longer run.

use super::*;
use crate::platform::cross::{
    atlas::WgpuAtlas,
    compositor::CompositorTarget,
    render_context::{WgpuContext, WgpuOptions},
    renderer::WgpuRenderer,
};
use crate::scene::Primitive;
use crate::{
    AnyView, Context, Entity, ListAlignment, ListState, Render, ScrollHandle, StyleRefinement,
    TestAppContext, UniformListScrollHandle, canvas, deferred, div, list, prelude::*, uniform_list,
};
use std::{cell::RefCell, collections::VecDeque, fmt::Write as _, rc::Rc, sync::Arc};

// ---------------------------------------------------------------------------
// The tree under test
// ---------------------------------------------------------------------------

type Log = Rc<RefCell<Vec<String>>>;

/// How a card retains its content.
#[derive(Clone, Copy, PartialEq)]
enum CardKind {
    Plain,
    Layer,
    KeyedLayer,
}

struct Header {
    buttons: usize,
    log: Log,
}

impl Render for Header {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .gap(px(2.))
            .bg(crate::blue())
            .children((0..self.buttons).map(|index| {
                let log = self.log.clone();
                div()
                    .id(("button", index))
                    .w(px(12.))
                    .h(px(12.))
                    .cursor_pointer()
                    .bg(crate::red())
                    .hover(|style| style.bg(crate::green()))
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        log.borrow_mut().push(format!("header button {index}"))
                    })
            }))
    }
}

struct Side {
    scroll: UniformListScrollHandle,
    revision: usize,
    log: Log,
}

impl Render for Side {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let log = self.log.clone();
        let revision = self.revision;
        uniform_list("side-rows", 60, move |range, _, _| {
            range
                .map(|index| {
                    let log = log.clone();
                    div()
                        .id(("side-row", index))
                        .h(px(14.))
                        .w_full()
                        .hover(|style| style.bg(crate::yellow()))
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            log.borrow_mut().push(format!("side row {index}"))
                        })
                        .child(format!("row {index} r{revision}"))
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
    }
}

struct Card {
    index: usize,
    revision: usize,
    kind: CardKind,
    popup: bool,
    focus: FocusHandle,
    log: Log,
}

impl Render for Card {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (index, revision) = (self.index, self.revision);
        let log = self.log.clone();
        let key_log = self.log.clone();
        let paint_log = self.log.clone();
        let rows = div()
            .id("rows")
            .flex()
            .flex_col()
            .children((0..3).map(|row| {
                let log = log.clone();
                div()
                    .id(("card-row", row))
                    .h(px(8.))
                    .w(px(30. + ((revision + row) % 5) as f32 * 9.))
                    .bg(crate::green().opacity(0.5))
                    .hover(|style| style.bg(crate::red()))
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        log.borrow_mut()
                            .push(format!("card {index} row {row} r{revision}"))
                    })
            }));
        let body = div()
            .id("card-body")
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(1.))
            .child(
                div()
                    .id("title")
                    .track_focus(&self.focus)
                    .focus(|style| style.bg(crate::white()))
                    .on_key_down(move |_, _, _| {
                        key_log.borrow_mut().push(format!("card {index} key"))
                    })
                    .h(px(10.))
                    .child(format!("card {index} v{revision}")),
            )
            .child(rows)
            .child(
                canvas(
                    |bounds, window, _| window.insert_hitbox(bounds, crate::HitboxBehavior::Normal),
                    move |_, hitbox, window, _| {
                        window.on_mouse_event(move |_: &MouseDownEvent, phase, window, _| {
                            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                                paint_log
                                    .borrow_mut()
                                    .push(format!("card {index} canvas r{revision}"))
                            }
                        });
                    },
                )
                .w(px(20.))
                .h(px(6.)),
            )
            .when(self.popup, |body| {
                let log = self.log.clone();
                body.child(deferred(
                    div()
                        .id("popup")
                        .absolute()
                        .top(px(4.))
                        .left(px(40.))
                        .w(px(36.))
                        .h(px(18.))
                        .occlude()
                        .bg(crate::yellow())
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            log.borrow_mut().push(format!("card {index} popup"))
                        }),
                ))
            });
        let shell = div()
            .id(("card", index))
            .size_full()
            .border_1()
            .border_color(crate::black());
        match self.kind {
            CardKind::Plain => shell.child(body),
            CardKind::Layer => shell.layer().child(body),
            CardKind::KeyedLayer => shell
                .layer_keyed((revision as u64) << 1 | self.popup as u64)
                .child(body),
        }
    }
}

/// An isolated view whose height follows its content.
struct Leaf {
    height: f32,
    revision: usize,
}

impl Render for Leaf {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .h(px(self.height))
            .bg(if self.revision % 2 == 0 {
                crate::red()
            } else {
                crate::blue()
            })
    }
}

struct Body {
    scroll: ScrollHandle,
    cards: Vec<Entity<Card>>,
    leaf: Entity<Leaf>,
    list: ListState,
    extra: bool,
    popup: bool,
    log: Log,
}

impl Render for Body {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let log = self.log.clone();
        let popup_log = self.log.clone();
        let cached = || {
            StyleRefinement::default()
                .w(px(120.))
                .h(px(58.))
                .flex_none()
        };
        div()
            .id("body-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .gap(px(3.))
            .children(
                self.cards
                    .iter()
                    .map(|card| AnyView::from(card.clone()).cached(cached())),
            )
            .child(
                AnyView::from(self.leaf.clone())
                    .cached_auto_height(StyleRefinement::default().w(px(100.)))
                    .isolated(),
            )
            .child(
                list(self.list.clone(), move |index, _, _| {
                    let log = log.clone();
                    div()
                        .id(("list-item", index))
                        .h(px(8. + (index % 4) as f32 * 4.))
                        .w_full()
                        .bg(if index % 2 == 0 {
                            crate::white()
                        } else {
                            crate::black()
                        })
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            log.borrow_mut().push(format!("list item {index}"))
                        })
                        .into_any_element()
                })
                .w_full()
                .h(px(50.))
                .flex_none(),
            )
            .when(self.extra, |body| {
                body.child(div().h(px(9.)).w_full().flex_none().bg(crate::yellow()))
            })
            .when(self.popup, |body| {
                body.child(deferred(
                    div()
                        .id("body-popup")
                        .absolute()
                        .top(px(12.))
                        .left(px(10.))
                        .w(px(50.))
                        .h(px(30.))
                        .occlude()
                        .bg(crate::green())
                        .on_mouse_down(MouseButton::Left, move |_, _, _| {
                            popup_log.borrow_mut().push("body popup".into())
                        }),
                ))
            })
    }
}

struct Root {
    header: Entity<Header>,
    side: Entity<Side>,
    body: Entity<Body>,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(crate::black())
            .child(div().w_full().h(px(20.)).flex_none().child(
                AnyView::from(self.header.clone()).cached(StyleRefinement::default().size_full()),
            ))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div().w(px(80.)).h_full().child(
                            AnyView::from(self.side.clone())
                                .cached(StyleRefinement::default().size_full()),
                        ),
                    )
                    .child(
                        div().flex_1().h_full().child(
                            AnyView::from(self.body.clone())
                                .cached(StyleRefinement::default().size_full()),
                        ),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------
// One window
// ---------------------------------------------------------------------------

const MAX_WIDTH: f32 = 400.;
const MAX_HEIGHT: f32 = 300.;

thread_local! {
    /// Windows opened on this thread get a compositor target that keeps the
    /// frame it drew last, as the threaded driver does: the window then builds
    /// every scene while the compositor still shares the previous one.
    static COMPOSITOR_HOLDS_LAST_FRAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Draw every frame of `handle` through a headless renderer, and keep the
/// pixels of the latest.
fn attach_headless_renderer(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    context: &Arc<WgpuContext>,
) -> Rc<RefCell<Vec<u8>>> {
    let presented: Rc<RefCell<Vec<u8>>> = Default::default();
    let atlas = Arc::new(WgpuAtlas::new(context.clone()));
    let scale = handle
        .update(cx, |_, window, _| window.scale_factor())
        .unwrap();
    let mut target = CompositorTarget::new(WgpuRenderer::new_headless(
        context.clone(),
        atlas.clone(),
        (MAX_WIDTH * scale) as u32,
        (MAX_HEIGHT * scale) as u32,
    ));
    if COMPOSITOR_HOLDS_LAST_FRAME.get() {
        target = target.keeping_last();
    }
    let sink_presented = presented.clone();
    handle
        .update(cx, |_, window, _| {
            window.sprite_atlas = atlas;
            window.test_frame_sink = Some(Box::new(move |packet| {
                target.present(packet);
                *sink_presented.borrow_mut() = target.renderer().read_back_frame();
                target.take_requests()
            }));
            window.refresh();
        })
        .unwrap();
    presented
}

struct Pane {
    handle: AnyWindowHandle,
    header: Entity<Header>,
    side: Entity<Side>,
    body: Entity<Body>,
    cards: Vec<Entity<Card>>,
    leaf: Entity<Leaf>,
    log: Log,
    presented: Rc<RefCell<Vec<u8>>>,
}

impl Pane {
    fn open(cx: &mut TestAppContext, gpu: Option<&Arc<WgpuContext>>) -> Self {
        let log: Log = Default::default();
        let (header, side, body, cards, leaf) = cx.update(|cx| {
            let header = cx.new(|_| Header {
                buttons: 4,
                log: log.clone(),
            });
            let side = cx.new(|_| Side {
                scroll: UniformListScrollHandle::new(),
                revision: 0,
                log: log.clone(),
            });
            let cards: Vec<_> = [CardKind::Plain, CardKind::Layer, CardKind::KeyedLayer]
                .into_iter()
                .cycle()
                .take(5)
                .enumerate()
                .map(|(index, kind)| {
                    cx.new(|cx| Card {
                        index,
                        revision: 0,
                        kind,
                        popup: false,
                        focus: cx.focus_handle().tab_stop(true),
                        log: log.clone(),
                    })
                })
                .collect();
            let leaf = cx.new(|_| Leaf {
                height: 12.,
                revision: 0,
            });
            let list = ListState::new(20, ListAlignment::Top, px(20.)).measure_all();
            list.set_smooth_scroll_enabled(false);
            let body = cx.new(|_| Body {
                scroll: ScrollHandle::new(),
                cards: cards.clone(),
                leaf: leaf.clone(),
                list,
                extra: false,
                popup: false,
                log: log.clone(),
            });
            (header, side, body, cards, leaf)
        });
        let window = cx.open_window(size(px(MAX_WIDTH), px(MAX_HEIGHT)), {
            let (header, side, body) = (header.clone(), side.clone(), body.clone());
            move |_, _| Root { header, side, body }
        });
        let handle: AnyWindowHandle = window.into();
        let presented = match gpu {
            Some(context) => attach_headless_renderer(cx, handle, context),
            None => Default::default(),
        };
        cx.run_until_parked();
        let pane = Pane {
            handle,
            header,
            side,
            body,
            cards,
            leaf,
            log,
            presented,
        };
        // Scroll containers and auto-height views measure themselves on their
        // first frame.
        pane.draw_from_scratch(cx);
        pane
    }

    /// Redraw with every cache dropped.
    fn draw_from_scratch(&self, cx: &mut TestAppContext) {
        self.handle
            .update(cx, |_, window, cx| {
                window.layers.clear();
                window.refresh();
                window.draw(cx).clear();
            })
            .unwrap();
        cx.run_until_parked();
    }
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Op {
    NotifyHeader,
    NotifySide,
    NotifyBody,
    NotifyCard(usize),
    NotifyLeaf,
    HeaderButtons(usize),
    SideRevision,
    CardRevision(usize),
    CardPopup(usize),
    LeafHeight(u8),
    LeafColor,
    ToggleExtra,
    ToggleBodyPopup,
    ListSplice(usize, usize),
    Wheel { x: f32, y: f32, dy: f32 },
    MouseMove { x: f32, y: f32 },
    Resize { width: f32, height: f32 },
    FocusNext,
    Key,
    ViewportFrame,
}

impl Pane {
    fn apply(&self, cx: &mut TestAppContext, op: &Op) {
        match *op {
            Op::NotifyHeader => cx.update_entity(&self.header, |_, cx| cx.notify()),
            Op::NotifySide => cx.update_entity(&self.side, |_, cx| cx.notify()),
            Op::NotifyBody => cx.update_entity(&self.body, |_, cx| cx.notify()),
            Op::NotifyCard(card) => cx.update_entity(&self.cards[card], |_, cx| cx.notify()),
            Op::NotifyLeaf => cx.update_entity(&self.leaf, |_, cx| cx.notify()),
            Op::HeaderButtons(buttons) => cx.update_entity(&self.header, |header, cx| {
                header.buttons = buttons;
                cx.notify();
            }),
            Op::SideRevision => cx.update_entity(&self.side, |side, cx| {
                side.revision += 1;
                cx.notify();
            }),
            Op::CardRevision(card) => cx.update_entity(&self.cards[card], |card, cx| {
                card.revision += 1;
                cx.notify();
            }),
            Op::CardPopup(card) => cx.update_entity(&self.cards[card], |card, cx| {
                card.popup = !card.popup;
                cx.notify();
            }),
            Op::LeafHeight(step) => cx.update_entity(&self.leaf, |leaf, cx| {
                leaf.height = 8. + step as f32 * 6.;
                cx.notify();
            }),
            Op::LeafColor => cx.update_entity(&self.leaf, |leaf, cx| {
                leaf.revision += 1;
                cx.notify();
            }),
            Op::ToggleExtra => cx.update_entity(&self.body, |body, cx| {
                body.extra = !body.extra;
                cx.notify();
            }),
            Op::ToggleBodyPopup => cx.update_entity(&self.body, |body, cx| {
                body.popup = !body.popup;
                cx.notify();
            }),
            Op::ListSplice(at, count) => cx.update_entity(&self.body, |body, cx| {
                let len = body.list.item_count();
                let at = at.min(len);
                body.list.splice(at..len.min(at + 2), count);
                cx.notify();
            }),
            Op::Wheel { x, y, dy } => {
                self.send(
                    cx,
                    crate::ScrollWheelEvent {
                        position: point(px(x), px(y)),
                        delta: crate::ScrollDelta::Pixels(point(px(0.), px(dy))),
                        ..Default::default()
                    },
                );
            }
            Op::MouseMove { x, y } => self.send(
                cx,
                crate::MouseMoveEvent {
                    position: point(px(x), px(y)),
                    modifiers: Default::default(),
                    pressed_button: None,
                },
            ),
            Op::Resize { width, height } => {
                cx.simulate_window_resize(self.handle, size(px(width), px(height)))
            }
            Op::FocusNext => self
                .handle
                .update(cx, |_, window, cx| window.focus_next(cx))
                .unwrap(),
            Op::Key => cx.simulate_keystrokes(self.handle, "x"),
            Op::ViewportFrame => self
                .handle
                .update(cx, |_, window, cx| {
                    window.refresh_buffers();
                    if !window.present_previous_scene_if_display_only(cx) {
                        window.draw(cx).clear();
                    }
                })
                .unwrap(),
        }
        cx.run_until_parked();
    }

    fn send(&self, cx: &mut TestAppContext, event: impl crate::InputEvent) {
        cx.test_window(self.handle)
            .simulate_input(event.to_platform_input());
        cx.run_until_parked();
    }

    /// Press at `position`, then put the pointer back.
    fn click(&self, cx: &mut TestAppContext, position: Point<Pixels>, pointer: Point<Pixels>) {
        let moved = |position| crate::MouseMoveEvent {
            position,
            modifiers: Default::default(),
            pressed_button: None,
        };
        self.send(cx, moved(position));
        self.send(
            cx,
            crate::MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            },
        );
        self.send(
            cx,
            crate::MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Default::default(),
                click_count: 1,
            },
        );
        self.send(cx, moved(pointer));
    }
}

// ---------------------------------------------------------------------------
// The oracle
// ---------------------------------------------------------------------------

/// One thing drawn, in scaled window coordinates, independent of how the
/// frame came to hold it (flat array, slab span or layer texture).
#[derive(Clone)]
struct Drawn {
    key: String,
    visible: Bounds<ScaledPixels>,
}

struct Snapshot {
    /// In draw order.
    drawn: Vec<Drawn>,
    hitboxes: Vec<String>,
    hits: Vec<String>,
    cursors: Vec<String>,
    listeners: Vec<(u64, usize)>,
    input_handlers: usize,
    focus_order: Vec<Option<usize>>,
    focused: Option<usize>,
    dispatch: (usize, Vec<String>),
    scroll: String,
}

fn rect(bounds: &Bounds<ScaledPixels>) -> String {
    format!(
        "[{:.1},{:.1} {:.1}x{:.1}]",
        bounds.origin.x.0, bounds.origin.y.0, bounds.size.width.0, bounds.size.height.0
    )
}

fn push_drawn(
    out: &mut Vec<Drawn>,
    primitive: &Primitive,
    offset: Point<ScaledPixels>,
    clip: Option<Bounds<ScaledPixels>>,
) {
    let moved = |bounds: Bounds<ScaledPixels>| Bounds {
        origin: bounds.origin + offset,
        size: bounds.size,
    };
    let (kind, bounds, mask, detail) = match primitive {
        Primitive::Quad(q) => (
            "quad",
            q.bounds,
            q.content_mask.bounds,
            format!(
                "bg={:?} border={:?} {:?} radii={:?} widths={:?}",
                q.background, q.border_color, q.border_style, q.corner_radii, q.border_widths
            ),
        ),
        Primitive::Shadow(s) => (
            "shadow",
            s.bounds,
            s.content_mask.bounds,
            format!("{:?} blur={:?}", s.color, s.blur_radius),
        ),
        Primitive::Underline(u) => (
            "underline",
            u.bounds,
            u.content_mask.bounds,
            format!("{:?} {:?} wavy={}", u.color, u.thickness, u.wavy),
        ),
        Primitive::MonochromeSprite(s) => (
            "glyph",
            s.bounds,
            s.content_mask.bounds,
            format!("{:?} tile={:?}", s.text_color, s.tile.bounds.size),
        ),
        Primitive::PolychromeSprite(s) => (
            "image",
            s.bounds,
            s.content_mask.bounds,
            format!("opacity={} tile={:?}", s.opacity, s.tile.bounds.size),
        ),
        Primitive::Path(p) => (
            "path",
            p.bounds,
            p.content_mask.bounds,
            format!("{:?} vertices={}", p.color, p.vertices.len()),
        ),
        Primitive::Surface(s) => ("surface", s.bounds, s.content_mask.bounds, String::new()),
        Primitive::BackdropFilter(f) => (
            "backdrop",
            f.bounds,
            f.content_mask.bounds,
            format!("blur={:?}", f.blur_radius),
        ),
        Primitive::FilterBoundary(f) => (
            "filter boundary",
            f.bounds,
            f.content_mask.bounds,
            format!("start={} blur={:?}", f.is_start, f.blur_radius),
        ),
    };
    let bounds = moved(bounds);
    let mut visible = bounds.intersect(&moved(mask));
    if let Some(clip) = clip {
        visible = visible.intersect(&clip);
    }
    if visible.size.width.0 <= 0.05 || visible.size.height.0 <= 0.05 {
        return;
    }
    out.push(Drawn {
        key: format!(
            "{kind} {} visible {} {detail}",
            rect(&bounds),
            rect(&visible)
        ),
        visible,
    });
}

/// Everything the frame puts on screen, resolving slab spans and layer
/// textures to the primitives they stand for.
fn display_list(window: &Window) -> Vec<Drawn> {
    let scale = window.scale_factor();
    let mut out = Vec::new();
    let origin = Point::default();
    for batch in window.rendered_frame.scene.frame_batches() {
        use crate::scene::{PrimitiveBatch as P, SceneBatch};
        match batch {
            SceneBatch::LayerSlab(index) => {
                let span = &window.rendered_frame.scene.layer_slab_spans[index];
                if span.texture.is_some() {
                    // Painted into the layer's texture, not onto the screen.
                    continue;
                }
                let offset = point(ScaledPixels(span.origin[0]), ScaledPixels(span.origin[1]));
                for run in &span.runs {
                    use crate::platform::cross::slab::SlabKind as K;
                    let range = run.start as usize..(run.start + run.count) as usize;
                    let packed = &span.packed;
                    let primitives: Vec<Primitive> = match run.kind {
                        K::Quads => packed.quads[range]
                            .iter()
                            .cloned()
                            .map(Into::into)
                            .collect(),
                        K::Shadows => packed.shadows[range]
                            .iter()
                            .cloned()
                            .map(Into::into)
                            .collect(),
                        K::Underlines => packed.underlines[range]
                            .iter()
                            .cloned()
                            .map(Into::into)
                            .collect(),
                        K::MonoSprites => packed.mono_sprites[range]
                            .iter()
                            .cloned()
                            .map(Primitive::MonochromeSprite)
                            .collect(),
                        K::PolySprites => packed.poly_sprites[range]
                            .iter()
                            .cloned()
                            .map(Primitive::PolychromeSprite)
                            .collect(),
                        K::Paths => panic!("the oracle's tree paints no paths"),
                    };
                    for primitive in &primitives {
                        push_drawn(&mut out, primitive, offset, None);
                    }
                }
            }
            SceneBatch::Primitives(batch) => {
                macro_rules! each {
                    ($items:expr, $variant:ident) => {
                        for item in $items {
                            push_drawn(&mut out, &Primitive::$variant(item.clone()), origin, None);
                        }
                    };
                }
                match batch {
                    P::Shadows(items) => each!(items, Shadow),
                    P::Quads(items) => each!(items, Quad),
                    P::Paths(items) => each!(items, Path),
                    P::Underlines(items) => each!(items, Underline),
                    P::MonochromeSprites { sprites, .. } => each!(sprites, MonochromeSprite),
                    P::PolychromeSprites { sprites, .. } => each!(sprites, PolychromeSprite),
                    P::BackdropFilters(items) => each!(items, BackdropFilter),
                    P::Surfaces(items) => {
                        for surface in items {
                            if let crate::scene::SurfaceContent::Layer(_, key, _) = surface.content {
                                let layer = &window.layers[&key];
                                let shift = layer.content_offset.scale(scale);
                                for item in &layer.items {
                                    match item {
                                        crate::layer::LayerItem::Primitive(primitive) => {
                                            push_drawn(
                                                &mut out,
                                                primitive,
                                                shift,
                                                Some(surface.content_mask.bounds),
                                            )
                                        }
                                        crate::layer::LayerItem::Nested(_) => {
                                            panic!("a texture layer holds no nested layer")
                                        }
                                    }
                                }
                            } else {
                                push_drawn(
                                    &mut out,
                                    &Primitive::Surface(surface.clone()),
                                    origin,
                                    None,
                                );
                            }
                        }
                    }
                    P::FilterBoundary(index) => push_drawn(
                        &mut out,
                        &Primitive::FilterBoundary(
                            window.rendered_frame.scene.filter_boundaries[index].clone(),
                        ),
                        origin,
                        None,
                    ),
                }
            }
        }
    }
    out
}

impl Pane {
    fn snapshot(&self, cx: &mut TestAppContext) -> Snapshot {
        let cards = self.cards.clone();
        let focus_ids: Vec<FocusId> =
            cx.update(|cx| cards.iter().map(|card| card.read(cx).focus.id).collect());
        let (side_scroll, body_scroll, list_top) = cx.update(|cx| {
            let body = self.body.read(cx);
            (
                self.side.read(cx).scroll.0.borrow().base_handle.offset(),
                body.scroll.offset(),
                body.list.logical_scroll_top(),
            )
        });
        self.handle
            .update(cx, |_, window, _| {
                let frame = &window.rendered_frame;
                let name = |id: FocusId| focus_ids.iter().position(|other| *other == id);
                let index_of = |id: HitboxId| frame.hitboxes.iter().position(|h| h.id == id);
                let hitboxes = frame
                    .hitboxes
                    .iter()
                    .map(|hitbox| {
                        let visible = hitbox.bounds.intersect(&hitbox.content_mask.bounds);
                        format!(
                            "{:?} visible {:?} {:?}",
                            hitbox.bounds, visible, hitbox.behavior
                        )
                    })
                    .collect();
                let mut hits = Vec::new();
                let viewport = window.viewport_size;
                let mut y = 3.;
                while y < viewport.height.0 {
                    let mut x = 3.;
                    while x < viewport.width.0 {
                        let hit = frame.hit_test(point(px(x), px(y)), &window.layers);
                        let ids: Vec<_> = hit.ids.iter().map(|id| index_of(*id)).collect();
                        hits.push(format!(
                            "at ({x},{y}) hitboxes {ids:?} hovered {}",
                            hit.hover_hitbox_count
                        ));
                        x += 11.;
                    }
                    y += 7.;
                }
                let cursors = frame
                    .cursor_styles
                    .iter()
                    .map(|cursor| {
                        format!(
                            "{:?} on hitbox {:?}",
                            cursor.style,
                            cursor.hitbox_id.and_then(index_of)
                        )
                    })
                    .collect();
                let mut listeners: std::collections::BTreeMap<u64, usize> = Default::default();
                for entry in frame.mouse_listeners.iter().flatten() {
                    *listeners.entry(entry.discriminator).or_default() += 1;
                }
                let mut focus_order = Vec::new();
                let mut current: Option<FocusHandle> = None;
                for _ in 0..focus_ids.len() + 2 {
                    current = frame.tab_stops.next(current.as_ref().map(|h| &h.id));
                    let Some(handle) = &current else { break };
                    let id = name(handle.id);
                    if focus_order.contains(&id) {
                        break;
                    }
                    focus_order.push(id);
                }
                Snapshot {
                    drawn: display_list(window),
                    hitboxes,
                    hits,
                    cursors,
                    listeners: listeners.into_iter().collect(),
                    input_handlers: frame.input_handlers.iter().flatten().count(),
                    focus_order,
                    focused: window.focus.and_then(name),
                    dispatch: frame.dispatch_tree.oracle_summary(),
                    scroll: format!("side {side_scroll:?} body {body_scroll:?} list {list_top:?}"),
                }
            })
            .unwrap()
    }
}

/// The first differences between two lists, or nothing.
fn diff_lists(what: &str, live: &[String], truth: &[String], report: &mut String) {
    if live == truth {
        return;
    }
    let _ = writeln!(
        report,
        "{what} differ (live has {}, truth has {}):",
        live.len(),
        truth.len()
    );
    let mut shown = 0;
    for index in 0..live.len().max(truth.len()) {
        if live.get(index) != truth.get(index) {
            let _ = writeln!(
                report,
                "  #{index}\n    live:  {}\n    truth: {}",
                live.get(index).map_or("-", String::as_str),
                truth.get(index).map_or("-", String::as_str)
            );
            shown += 1;
            if shown == 5 {
                break;
            }
        }
    }
}

/// What is painted must be the same set, and wherever two things overlap they
/// must be painted in the same order. (Things that don't overlap may be
/// batched in any order.)
fn diff_drawn(live: &[Drawn], truth: &[Drawn], report: &mut String) {
    let mut positions: collections::FxHashMap<&str, VecDeque<usize>> = Default::default();
    for (position, drawn) in live.iter().enumerate() {
        positions.entry(&drawn.key).or_default().push_back(position);
    }
    let mut matched = Vec::with_capacity(truth.len());
    let mut missing = Vec::new();
    for drawn in truth {
        match positions
            .get_mut(drawn.key.as_str())
            .and_then(VecDeque::pop_front)
        {
            Some(position) => matched.push(Some(position)),
            None => {
                matched.push(None);
                missing.push(&drawn.key);
            }
        }
    }
    let mut extra: Vec<usize> = positions.values().flatten().copied().collect();
    extra.sort_unstable();
    if !missing.is_empty() || !extra.is_empty() {
        let _ = writeln!(
            report,
            "painted primitives differ: {} missing from live, {} only in live",
            missing.len(),
            extra.len()
        );
        for key in missing.iter().take(5) {
            let _ = writeln!(report, "  missing: {key}");
        }
        for position in extra.iter().take(5) {
            let _ = writeln!(report, "  extra:   {}", live[*position].key);
        }
        return;
    }
    let overlaps = |a: &Bounds<ScaledPixels>, b: &Bounds<ScaledPixels>| {
        let both = a.intersect(b);
        both.size.width.0 > 0.05 && both.size.height.0 > 0.05
    };
    for later in 0..truth.len() {
        for earlier in 0..later {
            if matched[earlier] > matched[later]
                && overlaps(&truth[earlier].visible, &truth[later].visible)
            {
                let _ = writeln!(
                    report,
                    "paint order differs for overlapping primitives: truth paints\n  {}\n  below {}\n  live paints them the other way round",
                    truth[earlier].key, truth[later].key
                );
                return;
            }
        }
    }
}

fn diff_snapshots(live: &Snapshot, truth: &Snapshot) -> String {
    let mut report = String::new();
    diff_drawn(&live.drawn, &truth.drawn, &mut report);
    diff_lists("hitboxes", &live.hitboxes, &truth.hitboxes, &mut report);
    diff_lists("hit tests", &live.hits, &truth.hits, &mut report);
    diff_lists("cursor styles", &live.cursors, &truth.cursors, &mut report);
    if live.listeners != truth.listeners {
        let _ = writeln!(
            report,
            "mouse listeners per event type differ: live {:?}, truth {:?}",
            live.listeners, truth.listeners
        );
    }
    if live.input_handlers != truth.input_handlers {
        let _ = writeln!(report, "input handler counts differ");
    }
    if (&live.focus_order, live.focused) != (&truth.focus_order, truth.focused) {
        let _ = writeln!(
            report,
            "focus differs: live {:?} focused {:?}, truth {:?} focused {:?}",
            live.focus_order, live.focused, truth.focus_order, truth.focused
        );
    }
    if live.dispatch != truth.dispatch {
        let _ = writeln!(
            report,
            "dispatch trees differ: live {:?}, truth {:?}",
            live.dispatch, truth.dispatch
        );
    }
    if live.scroll != truth.scroll {
        let _ = writeln!(
            report,
            "scroll positions differ:\n  live:  {}\n  truth: {}",
            live.scroll, truth.scroll
        );
    }
    report
}

fn diff_pixels(live: &[u8], truth: &[u8], width: u32) -> Option<String> {
    let mut count = 0usize;
    let (mut min, mut max) = ((u32::MAX, u32::MAX), (0, 0));
    for (index, (a, b)) in live.chunks(4).zip(truth.chunks(4)).enumerate() {
        if a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > 3) {
            count += 1;
            let (x, y) = (index as u32 % width, index as u32 / width);
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }
    }
    (count > 0).then(|| format!("{count} pixels differ, in device rect {min:?}..={max:?}\n"))
}

// ---------------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pointer(&mut self) -> Point<Pixels> {
        point(
            px(self.below(MAX_WIDTH as u64) as f32 + 0.5),
            px(self.below(MAX_HEIGHT as u64) as f32 + 0.5),
        )
    }

    fn op(&mut self) -> Op {
        match self.below(26) {
            0 => Op::NotifyHeader,
            1 => Op::NotifySide,
            2 => Op::NotifyBody,
            3 => Op::NotifyCard(self.below(5) as usize),
            4 => Op::NotifyLeaf,
            5 => Op::HeaderButtons(self.below(9) as usize),
            6 => Op::SideRevision,
            7 | 8 => Op::CardRevision(self.below(5) as usize),
            9 => Op::CardPopup(self.below(5) as usize),
            10 => Op::LeafHeight(self.below(4) as u8),
            11 => Op::LeafColor,
            12 => Op::ToggleExtra,
            13 => Op::ToggleBodyPopup,
            14 => Op::ListSplice(self.below(20) as usize, self.below(4) as usize),
            15..=18 => {
                let at = self.pointer();
                Op::Wheel {
                    x: at.x.0,
                    y: at.y.0,
                    dy: (self.below(9) as f32 - 4.) * 13.,
                }
            }
            19..=21 => {
                let at = self.pointer();
                Op::MouseMove {
                    x: at.x.0,
                    y: at.y.0,
                }
            }
            22 => Op::Resize {
                width: [240., 320., 400.][self.below(3) as usize],
                height: [180., 240., 300.][self.below(3) as usize],
            },
            23 => Op::FocusNext,
            24 => Op::Key,
            _ => Op::ViewportFrame,
        }
    }
}

struct Harness {
    live: Pane,
    truth: Pane,
    pixels: bool,
    /// The operations so far, for the failure report.
    history: Vec<String>,
    pointer: Point<Pixels>,
}

impl Harness {
    fn new(cx: &mut TestAppContext) -> Self {
        let gpu = WgpuContext::new(&WgpuOptions::default()).ok().map(Arc::new);
        let live = Pane::open(cx, gpu.as_ref());
        let truth = Pane::open(cx, gpu.as_ref());
        Harness {
            live,
            truth,
            pixels: gpu.is_some(),
            history: Vec::new(),
            pointer: point(px(-1.), px(-1.)),
        }
    }

    /// Apply `op` to both windows and compare them. `probes` are positions to
    /// click afterwards, to compare which listeners run.
    fn step(
        &mut self,
        cx: &mut TestAppContext,
        op: Op,
        probes: &[Point<Pixels>],
    ) -> std::result::Result<(), String> {
        self.history.push(format!("{op:?}"));
        if let Op::Wheel { x, y, .. } = op {
            // A pointer reaches a wheel's position by moving there first; a
            // wheel alone repaints no hover style (as on the platforms).
            if point(px(x), px(y)) != self.pointer {
                self.live.apply(cx, &Op::MouseMove { x, y });
                self.truth.apply(cx, &Op::MouseMove { x, y });
            }
        }
        if let Op::MouseMove { x, y } | Op::Wheel { x, y, .. } = op {
            self.pointer = point(px(x), px(y));
        }
        self.live.log.borrow_mut().clear();
        self.truth.log.borrow_mut().clear();
        self.live.apply(cx, &op);
        self.truth.apply(cx, &op);
        if matches!(op, Op::Key) {
            let live = self.live.log.borrow().clone();
            let truth = self.truth.log.borrow().clone();
            if live != truth {
                return Err(format!(
                    "a key ran different listeners:\n  live:  {live:?}\n  truth: {truth:?}\n"
                ));
            }
        }
        self.check(cx)?;

        for &probe in probes {
            self.live.log.borrow_mut().clear();
            self.truth.log.borrow_mut().clear();
            self.live.click(cx, probe, self.pointer);
            self.truth.click(cx, probe, self.pointer);
            let live = self.live.log.borrow().clone();
            let truth = self.truth.log.borrow().clone();
            if live != truth {
                return Err(format!(
                    "a click at {probe:?} ran different listeners:\n  live:  {live:?}\n  truth: {truth:?}\n"
                ));
            }
            self.history.push(format!("click {probe:?}"));
        }
        if !probes.is_empty() {
            self.check(cx)?;
        }
        Ok(())
    }

    fn check(&mut self, cx: &mut TestAppContext) -> std::result::Result<(), String> {
        self.truth.draw_from_scratch(cx);
        let live = self.live.snapshot(cx);
        let truth = self.truth.snapshot(cx);
        let mut report = diff_snapshots(&live, &truth);
        if self.pixels {
            let scale = self
                .live
                .handle
                .update(cx, |_, window, _| window.scale_factor())
                .unwrap();
            let live = self.live.presented.borrow();
            let truth = self.truth.presented.borrow();
            if let Some(pixels) = diff_pixels(&live, &truth, (MAX_WIDTH * scale) as u32) {
                report.push_str(&pixels);
            }
        }
        if report.is_empty() {
            Ok(())
        } else {
            Err(report)
        }
    }

    fn expect(&mut self, cx: &mut TestAppContext, label: &str, op: Op, probes: &[Point<Pixels>]) {
        if let Err(report) = self.step(cx, op, probes) {
            panic!(
                "{label}: the retained frame differs from a frame built from scratch\n{report}operations: {}",
                self.history.join(", ")
            );
        }
    }
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

fn run_seed(cx: &mut TestAppContext, seed: u64, steps: u64) {
    let mut rng = Rng(seed);
    let mut harness = Harness::new(cx);
    harness
        .check(cx)
        .unwrap_or_else(|report| panic!("seed {seed}: the first frames already differ\n{report}"));
    for step in 0..steps {
        let op = rng.op();
        let probes: Vec<_> = (0..2).map(|_| rng.pointer()).collect();
        let probes = if step % 3 == 0 { &probes[..] } else { &[] };
        harness.expect(
            cx,
            &format!("seed {seed} step {step} (WGPUI_STRESS_SEED={seed} replays it)"),
            op,
            probes,
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A fixed tour of the operations, so a plain regression has a short history.
#[gpui::test]
fn a_scripted_tour_matches_a_frame_built_from_scratch(cx: &mut TestAppContext) {
    let mut harness = Harness::new(cx);
    harness
        .check(cx)
        .unwrap_or_else(|report| panic!("first frames: {report}"));
    let probes = [
        point(px(5.), px(8.)),
        point(px(30.), px(60.)),
        point(px(100.), px(40.)),
        point(px(120.), px(100.)),
    ];
    let ops = [
        Op::NotifyHeader,
        Op::HeaderButtons(8),
        Op::NotifyBody,
        Op::HeaderButtons(0),
        Op::NotifyBody,
        Op::HeaderButtons(5),
        Op::MouseMove { x: 100., y: 40. },
        Op::CardRevision(1),
        Op::NotifyBody,
        Op::CardRevision(2),
        Op::LeafColor,
        Op::LeafHeight(3),
        Op::NotifyHeader,
        Op::Wheel {
            x: 150.,
            y: 100.,
            dy: -39.,
        },
        Op::MouseMove { x: 100., y: 50. },
        Op::Wheel {
            x: 30.,
            y: 100.,
            dy: -52.,
        },
        Op::NotifyCard(0),
        Op::CardPopup(1),
        Op::NotifyBody,
        Op::HeaderButtons(2),
        Op::CardPopup(1),
        Op::ToggleBodyPopup,
        Op::NotifyHeader,
        Op::ToggleBodyPopup,
        Op::ToggleExtra,
        Op::ViewportFrame,
        Op::ListSplice(1, 3),
        Op::FocusNext,
        Op::Key,
        Op::FocusNext,
        Op::Key,
        Op::Resize {
            width: 240.,
            height: 180.,
        },
        Op::NotifyBody,
        Op::Resize {
            width: 400.,
            height: 300.,
        },
        Op::SideRevision,
        Op::NotifyHeader,
    ];
    for (index, op) in ops.into_iter().enumerate() {
        harness.expect(cx, &format!("tour step {index}"), op, &probes);
    }
}

#[gpui::test]
fn random_operations_match_a_frame_built_from_scratch(cx: &mut TestAppContext) {
    let steps = env_number("WGPUI_STRESS_STEPS").unwrap_or(40);
    let seeds: Vec<u64> = match env_number("WGPUI_STRESS_SEED") {
        Some(seed) => vec![seed],
        None => (1..=env_number("WGPUI_STRESS_SEEDS").unwrap_or(3)).collect(),
    };
    for seed in seeds {
        eprintln!("stress seed {seed}, {steps} steps");
        run_seed(cx, seed, steps);
    }
}

/// The random stress with the compositor holding the scene it drew last (the
/// threaded driver's ownership): the window builds every next frame and
/// replays out of its rendered one while a packet shares the rendered scene.
/// Nothing may change a shared scene (`FrameScene` panics if anything does),
/// and pixels and hits must still match. (The pool's rotation, which needs
/// the compositor to draw after the window's clear, is
/// `frame_packet::tests::scenes_rotate_through_the_pool_while_a_compositor_holds_one`.)
#[gpui::test]
fn random_operations_match_with_the_compositor_holding_its_last_frame(cx: &mut TestAppContext) {
    COMPOSITOR_HOLDS_LAST_FRAME.set(true);
    for seed in 1..=2 {
        run_seed(cx, seed, 30);
    }
    COMPOSITOR_HOLDS_LAST_FRAME.set(false);
}

/// Seed 1 scrolls a card row out from under a still pointer at step 14. Hover
/// styles are resolved by a hit test taken before paint, which used to place
/// layer hitboxes by where each layer was the frame before.
#[gpui::test]
fn hover_follows_content_that_scrolls_under_a_still_pointer(cx: &mut TestAppContext) {
    run_seed(cx, 1, 15);
}

/// The oracle itself: it must report each kind of difference.
#[test]
fn the_oracle_reports_missing_extra_and_reordered_primitives() {
    let drawn = |key: &str, x: f32| Drawn {
        key: key.into(),
        visible: Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(0.)),
            size: size(ScaledPixels(10.), ScaledPixels(10.)),
        },
    };
    let report = |live: &[Drawn], truth: &[Drawn]| {
        let mut report = String::new();
        diff_drawn(live, truth, &mut report);
        report
    };
    let (a, b, apart) = (drawn("a", 0.), drawn("b", 5.), drawn("c", 100.));
    let truth = [a.clone(), b.clone(), apart.clone()];
    assert_eq!(report(&truth, &truth), "");
    assert_eq!(report(&[apart.clone(), a.clone(), b.clone()], &truth), "");
    assert!(report(&[b.clone(), a.clone(), apart.clone()], &truth).contains("order differs"));
    assert!(report(&truth[..2], &truth).contains("1 missing"));
    assert!(report(&truth, &truth[..2]).contains("1 only in live"));
}

struct KeyedPanel {
    focus: FocusHandle,
    log: Log,
}

impl Render for KeyedPanel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let log = self.log.clone();
        div().id("keyed").size(px(50.)).layer_keyed(0u64).child(
            div()
                .id("field")
                .track_focus(&self.focus)
                .size(px(20.))
                .bg(crate::red())
                .focus(|style| style.bg(crate::green()))
                .on_key_down(move |_, _, _| log.borrow_mut().push("key".into())),
        )
    }
}

/// The panel, and a focus target outside it.
struct KeyedHost(Entity<KeyedPanel>, FocusHandle);

impl Render for KeyedHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(
                AnyView::from(self.0.clone())
                    .cached(StyleRefinement::default().w(px(50.)).h(px(50.))),
            )
            .child(div().id("elsewhere").track_focus(&self.1).size(px(10.)))
    }
}

fn paints_green(cx: &mut crate::VisualTestContext) -> bool {
    let green = format!("{:?}", crate::green());
    cx.update(|window, _| {
        display_list(window)
            .iter()
            .any(|drawn| drawn.key.contains(&green))
    })
}

/// A keyed layer that composites while its view rebuilds runs `prepaint`, which
/// makes new dispatch nodes, but skips `paint`, which is what puts the key and
/// action listeners on them. Its focus style is painted, so a change of focus
/// has to re-record it.
#[gpui::test]
fn a_composited_keyed_layer_keeps_its_key_listeners(cx: &mut TestAppContext) {
    let log = Log::default();
    let (host, cx) = cx.add_window_view(|window, cx| {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let log = log.clone();
        KeyedHost(cx.new(|_| KeyedPanel { focus, log }), cx.focus_handle())
    });
    let view = cx.read(|cx| host.read(cx).0.clone());
    cx.run_until_parked();
    // A layer under the pointer re-renders; keep the pointer off it.
    cx.simulate_mouse_move(point(px(200.), px(200.)), None, Default::default());
    cx.simulate_keystrokes("x");
    assert_eq!(*log.borrow(), ["key"]);

    // Twice: the first rebuild still remembers the pointer having been inside.
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    cx.simulate_keystrokes("x");
    assert_eq!(*log.borrow(), ["key", "key"]);
    assert!(paints_green(cx), "the focused field paints its focus style");

    // Focus leaves the layer: its view rebuilds, its key holds.
    let focus = cx.read(|cx| view.read(cx).focus.clone());
    let elsewhere = cx.read(|cx| host.read(cx).1.clone());
    cx.update(|window, cx| window.focus(&elsewhere, cx));
    cx.run_until_parked();
    assert!(!paints_green(cx), "the field kept its focus style after losing focus");
    cx.update(|window, cx| window.focus(&focus, cx));
    cx.run_until_parked();
    assert!(paints_green(cx), "the refocused field lost its focus style");
    cx.simulate_keystrokes("x");
    assert_eq!(*log.borrow(), ["key", "key", "key"]);
}

struct ClickPanel {
    log: Log,
}

impl Render for ClickPanel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let log = self.log.clone();
        div().id("keyed").size(px(50.)).layer_keyed(0u64).child(
            div()
                .id("button")
                .size(px(20.))
                .bg(crate::red())
                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                    log.borrow_mut().push("click".into())
                }),
        )
    }
}

struct ClickHost(Entity<ClickPanel>);

impl Render for ClickHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(
            AnyView::from(self.0.clone()).cached(StyleRefinement::default().w(px(50.)).h(px(50.))),
        )
    }
}

/// A layer that composites replays last frame's listeners, which test their
/// own hitboxes, over a prepaint that ran again and made new ones. A press
/// with no move before it (the frame was not redrawn for the pointer) must
/// still reach the listener.
#[gpui::test]
fn a_composited_layer_takes_a_click_before_the_pointer_moves(cx: &mut TestAppContext) {
    let log = Log::default();
    let (host, cx) = cx.add_window_view(|_, cx| {
        let log = log.clone();
        ClickHost(cx.new(|_| ClickPanel { log }))
    });
    let view = cx.read(|cx| host.read(cx).0.clone());
    cx.run_until_parked();
    cx.simulate_mouse_move(point(px(200.), px(200.)), None, Default::default());
    for _ in 0..2 {
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    let composited = cx.update(|window, _| {
        window
            .layers
            .values()
            .any(|layer| layer.content_key == Some(0) && layer.has_content())
    });
    assert!(composited, "the keyed layer is retained");
    cx.simulate_event(crate::MouseDownEvent {
        button: MouseButton::Left,
        position: point(px(5.), px(5.)),
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    assert_eq!(*log.borrow(), ["click"]);
}

struct HoverLeaf {
    count: usize,
}

impl Render for HoverLeaf {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(format!("{}", self.count)).child(
            div()
                .id("bump")
                .w(px(30.))
                .h(px(20.))
                .bg(crate::red())
                .hover(|style| style.bg(crate::green()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.count += 1;
                        cx.notify();
                    }),
                ),
        )
    }
}

struct HoverHost(Entity<HoverLeaf>);

impl Render for HoverHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(
            AnyView::from(self.0.clone())
                .cached(StyleRefinement::default().w(px(100.)).h(px(60.)))
                .isolated(),
        )
    }
}

/// Stress shell, seed 1 steps 32-34: a press on a button in an isolated view
/// with no move before it, then the pointer leaves. The hover style must go.
#[gpui::test]
fn an_isolated_views_hover_follows_the_pointer_after_a_press(cx: &mut TestAppContext) {
    let (host, cx) = cx.add_window_view(|_, cx| HoverHost(cx.new(|_| HoverLeaf { count: 0 })));
    let leaf = cx.read(|cx| host.read(cx).0.clone());
    cx.run_until_parked();
    cx.simulate_mouse_move(point(px(300.), px(300.)), None, Default::default());
    // Make it an isolation boundary (the first notify renders it inline).
    for _ in 0..2 {
        leaf.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    assert!(!paints_green(cx), "setup: not hovered");
    let at = point(px(10.), px(30.));
    cx.simulate_event(crate::MouseDownEvent {
        button: MouseButton::Left,
        position: at,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    cx.simulate_event(crate::MouseUpEvent {
        button: MouseButton::Left,
        position: at,
        modifiers: Default::default(),
        click_count: 1,
    });
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| leaf.read(cx).count), 1, "the press reached the button");
    cx.simulate_mouse_move(at + point(px(1.), px(0.)), None, Default::default());
    assert!(paints_green(cx), "the pointer is on the button");
    cx.simulate_mouse_move(point(px(300.), px(300.)), None, Default::default());
    assert!(!paints_green(cx), "the button kept its hover style after the pointer left");
    cx.simulate_mouse_move(at, None, Default::default());
    assert!(paints_green(cx), "the button lost its hover style with the pointer on it");
    // The listeners the re-renders put back still take a press.
    cx.simulate_event(crate::MouseDownEvent {
        button: MouseButton::Left,
        position: at,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| leaf.read(cx).count), 2, "the second press was lost");
}

struct HoverTarget;

impl Render for HoverTarget {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("target")
            .size(px(40.))
            .bg(crate::red())
            .hover(|style| style.bg(crate::green()))
    }
}

struct ModalHost {
    target: Entity<HoverTarget>,
    modal: bool,
}

impl Render for ModalHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(
                AnyView::from(self.target.clone())
                    .cached(StyleRefinement::default().w(px(40.)).h(px(40.))),
            )
            .when(self.modal, |host| {
                host.child(deferred(
                    div()
                        .id("modal")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size(px(100.))
                        .occlude()
                        .bg(crate::blue()),
                ))
            })
    }
}

/// Stress shell, seed 1 step 21: a modal closes over a hover target with the
/// pointer resting on it. The target was cached under the modal, painted not
/// hovered; nothing moves, so only the frame can tell its hover listener.
#[gpui::test]
fn closing_a_modal_hovers_what_the_pointer_rests_on(cx: &mut TestAppContext) {
    let (host, cx) = cx.add_window_view(|_, cx| ModalHost {
        target: cx.new(|_| HoverTarget),
        modal: true,
    });
    cx.run_until_parked();
    cx.simulate_mouse_move(point(px(10.), px(10.)), None, Default::default());
    host.update(cx, |host, cx| {
        host.modal = false;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(paints_green(cx), "the target under the resting pointer is not hovered");
}

/// A layer big enough to be kept as a texture, coloured by `revision`.
struct Baked {
    revision: usize,
}

impl Render for Baked {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let color = if self.revision % 2 == 0 {
            crate::red()
        } else {
            crate::blue()
        };
        div().size_full().child(
            div()
                .id("baked")
                .absolute()
                .left(px(100.))
                .top(px(100.))
                .w(px(100.))
                .h(px(100.))
                .layer_with_policy(crate::LayerPolicy {
                    rasterize_above: 2,
                    ..Default::default()
                })
                .children((0..4).map(|row| {
                    div()
                        .h(px(20.))
                        .w(px(10. + row as f32 * 20.))
                        .bg(color)
                })),
        )
    }
}

/// A texture-retained layer bakes its texture only on the frame it records.
/// When that scene never reaches the renderer (a later draw replaced it before
/// it was presented), the next composite must not sample the old texture
/// forever: the renderer sees the content token it was not given and asks for
/// a re-record.
#[gpui::test]
fn a_dropped_texture_bake_is_baked_again(cx: &mut TestAppContext) {
    let Some(gpu) = WgpuContext::new(&WgpuOptions::default()).ok().map(Arc::new) else {
        return;
    };
    let view = cx.update(|cx| cx.new(|_| Baked { revision: 0 }));
    let window = cx.open_window(size(px(MAX_WIDTH), px(MAX_HEIGHT)), {
        let view = view.clone();
        move |_, _| BakedHost(view)
    });
    let handle: AnyWindowHandle = window.into();
    let presented = attach_headless_renderer(cx, handle, &gpu);
    cx.run_until_parked();
    let draw = |cx: &mut TestAppContext| {
        handle
            .update(cx, |_, window, cx| {
                window.refresh_buffers();
                window.draw(cx).clear();
            })
            .unwrap();
        cx.run_until_parked();
    };
    for _ in 0..3 {
        draw(cx);
    }
    let retained = handle
        .update(cx, |_, window, _| {
            window.layers.values().any(|layer| layer.texture_retained)
        })
        .unwrap();
    assert!(retained, "setup: the layer is kept as a texture");

    // The frame that records the new colour, and bakes it, is never drawn.
    let sink = handle
        .update(cx, |_, window, _| window.test_frame_sink.take())
        .unwrap();
    let counting = Counting::start();
    let baked = counting.measure_one("layer: rasterized", || {
        view.update(cx, |view, cx| {
            view.revision += 1;
            cx.notify();
        });
        cx.run_until_parked();
    });
    drop(counting);
    handle
        .update(cx, |_, window, _| window.test_frame_sink = sink)
        .unwrap();
    assert_eq!(baked, 1, "setup: the undrawn frame is the one that bakes");
    // One frame may be stale or blank while the re-record is requested.
    draw(cx);
    draw(cx);
    let live = presented.borrow().clone();

    handle
        .update(cx, |_, window, cx| {
            window.layers.clear();
            window.refresh();
            window.draw(cx).clear();
        })
        .unwrap();
    cx.run_until_parked();
    let scale = handle
        .update(cx, |_, window, _| window.scale_factor())
        .unwrap();
    if let Some(report) = diff_pixels(&live, &presented.borrow(), (MAX_WIDTH * scale) as u32) {
        panic!("the layer still shows the colour of a bake that was never drawn: {report}");
    }
}

/// Not cached: a cached view would composite the layer nested in its own.
struct BakedHost(Entity<Baked>);

impl Render for BakedHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

// ---------------------------------------------------------------------------
// Cost budgets
// ---------------------------------------------------------------------------

/// The counters a budget is set on. "layout nodes solved" is not something
/// Taffy reports; the nodes created and the measure callbacks stand in for it.
const COSTS: [&str; 9] = [
    "view: rendered",
    "frame: elements prepainted",
    "frame: elements painted",
    "frame: taffy nodes created",
    "taffy: layout computes",
    "taffy: measure calls",
    "layer: re-rendered",
    "upload: legacy bytes",
    "slab: bytes uploaded",
];

/// Turns the counters on for this thread, and off again even on a failure.
struct Counting(#[allow(dead_code)] parking_lot::MutexGuard<'static, ()>);

impl Counting {
    fn start() -> Self {
        let guard = crate::render_stats::exclusive();
        crate::render_stats::set_force_enabled(true);
        Counting(guard)
    }

    fn measure(&self, f: impl FnOnce()) -> [u64; 9] {
        crate::render_stats::reset();
        f();
        let counters = crate::render_stats::snapshot().counters;
        COSTS.map(|name| counters.get(name).copied().unwrap_or(0))
    }

    fn measure_one(&self, name: &str, f: impl FnOnce()) -> u64 {
        crate::render_stats::reset();
        f();
        crate::render_stats::snapshot()
            .counters
            .get(name)
            .copied()
            .unwrap_or(0)
    }
}

impl Drop for Counting {
    fn drop(&mut self) {
        crate::render_stats::set_force_enabled(false);
    }
}

/// Today's cost of a few frames of the stress tree. A change that lowers a
/// number should lower its budget; one that raises it has to say why.
#[gpui::test]
fn frame_costs_stay_within_budget(cx: &mut TestAppContext) {
    let gpu = WgpuContext::new(&WgpuOptions::default()).ok().map(Arc::new);
    let pane = Pane::open(cx, gpu.as_ref());
    // Let the first frames' one-off work pass, with the pointer off the window.
    for op in [Op::NotifyBody, Op::NotifyBody, Op::NotifyHeader] {
        pane.apply(cx, &op);
    }
    let counting = Counting::start();

    let scenarios: [(&str, Op, [u64; 9]); 5] = [
        (
            "viewport frame",
            Op::ViewportFrame,
            [0, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            "notify header",
            Op::NotifyHeader,
            [2, 14, 14, 13, 2, 0, 1, 6720, 0],
        ),
        (
            "notify one card",
            Op::NotifyCard(0),
            [4, 30, 30, 30, 8, 3, 4, 5880, 840],
        ),
        (
            "notify isolated leaf",
            Op::NotifyLeaf,
            [3, 22, 22, 21, 7, 0, 3, 5880, 0],
        ),
        (
            "scroll body",
            Op::Wheel {
                x: 150.,
                y: 100.,
                dy: -20.,
            },
            [8, 67, 67, 66, 12, 15, 11, 5544, 0],
        ),
    ];
    let mut report = String::new();
    let mut over = Vec::new();
    for (name, op, budget) in scenarios {
        let spent = counting.measure(|| pane.apply(cx, &op));
        report.push_str(&format!("{name}: {spent:?}\n"));
        for ((counter, spent), budget) in COSTS.iter().zip(spent).zip(budget) {
            // Without an adapter nothing is uploaded.
            if spent > budget && (gpu.is_some() || !counter.contains("bytes")) {
                over.push(format!("{name}: {counter} is {spent}, budget {budget}"));
            }
        }
    }
    eprintln!("{COSTS:?}\n{report}");
    assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
}
