//! The compositor core (`.agents/UI_COMPOSITOR_DESIGN.md`, step 1).
//!
//! Every window's renderer, and through it its swapchain, belongs to the
//! core, not to the window. The UI hands it finished frames as
//! [`FramePacket`]s (a shared scene, nothing copied) and reads what the
//! renderer asks back from a feedback queue.
//!
//! [`CompositorTarget`] is one window's output. [`Compositor`] files every
//! window's target and runs them with one of two drivers: **inline** (the
//! calling thread acquires, encodes and presents) or **threaded**
//! ([`super::compositor_thread`]). Both do the same work in the same order:
//! acquire a swapchain image first, then adopt the newest packet (late
//! latch), reclaim atlas pages no frame names any more, draw, present, queue
//! feedback. Tests and the headless renderer use the same [`CompositorTarget`].

use std::{cell::RefCell, collections::VecDeque, rc::Rc, sync::Arc};

use collections::FxHashMap;

use super::compositor_thread::ThreadedCompositor;
use super::renderer::{AcquiredFrame, WgpuRenderer};
use crate::frame_packet::{FramePacket, RendererRequests};

/// From the compositor back to the UI.
pub(crate) enum FromCompositor {
    /// Layers to record again and destroyed atlas pages, from one frame.
    Rerecord(RendererRequests),
}

/// One window's output: its renderer and what flows between it and the UI.
pub(crate) struct CompositorTarget {
    renderer: WgpuRenderer,
    /// The packet waiting to be drawn. Latest wins: a newer one supersedes it
    /// (keeping its captures).
    pending: Option<FramePacket>,
    /// Keep the last drawn packet, so a surface frame can be shown again
    /// without the UI (the threaded driver). The inline driver does not: the
    /// UI sends the scene again, and holding it would make the window build
    /// its next scene in a pooled one instead of in place.
    keep_last: bool,
    last: Option<FramePacket>,
    feedback: VecDeque<FromCompositor>,
}

impl CompositorTarget {
    pub(crate) fn new(renderer: WgpuRenderer) -> Self {
        Self {
            renderer,
            pending: None,
            keep_last: false,
            last: None,
            feedback: VecDeque::new(),
        }
    }

    /// See [`Self::keep_last`].
    pub(crate) fn keeping_last(mut self) -> Self {
        self.keep_last = true;
        self
    }

    pub(crate) fn renderer(&self) -> &WgpuRenderer {
        &self.renderer
    }

    pub(crate) fn renderer_mut(&mut self) -> &mut WgpuRenderer {
        &mut self.renderer
    }

    /// The packet drawn last, when kept.
    pub(crate) fn last(&self) -> Option<&FramePacket> {
        self.last.as_ref()
    }

    /// Hand over a finished frame. Replaces one not drawn yet.
    pub(crate) fn post(&mut self, mut packet: FramePacket) {
        if let Some(older) = self.pending.take() {
            crate::render_stats::count("compositor: packet superseded before drawing");
            packet.supersede(older);
        }
        self.pending = Some(packet);
    }

    /// Draw the pending packet: acquire first, then take the packet (late
    /// latch), then reclaim, draw and present. `false` when there was nothing
    /// to draw or no swapchain image; the packet then stays pending.
    pub(crate) fn present_pending(&mut self) -> bool {
        if self.pending.is_none() {
            return false;
        }
        let Some(acquired) = self.renderer.acquire() else {
            return false;
        };
        let packet = self.pending.take();
        self.draw_acquired(acquired, packet)
    }

    /// Draw into an image already acquired: `packet` when there is one
    /// (adopting it), else the packet drawn last again (a new surface frame
    /// under an unchanged UI). An acquired image is always presented (the
    /// locking rules: dropping one unpresented takes the device's snatch
    /// lock), with an empty scene if there is nothing else. `false` when
    /// there was no scene to draw.
    pub(crate) fn draw_acquired(
        &mut self,
        acquired: AcquiredFrame,
        packet: Option<FramePacket>,
    ) -> bool {
        let Some(packet) = packet else {
            match &self.last {
                Some(last) => {
                    let scene = last.scene.clone();
                    self.renderer.render(acquired, &scene, Vec::new());
                    self.collect_feedback();
                    return true;
                }
                None => {
                    self.renderer.render(acquired, &crate::Scene::default(), Vec::new());
                    return false;
                }
            }
        };
        let FramePacket {
            scene,
            epoch,
            exports,
            captures,
            pool,
        } = packet;
        // No frame older than this one is drawn again: pages retired before
        // it was built can go (step 2).
        self.renderer.atlas().reclaim(epoch);
        self.renderer.set_texture_export_snapshots(exports);
        self.renderer.render(acquired, &scene, captures);
        self.collect_feedback();
        if let Some(previous) = self.last.take() {
            previous.retire();
        }
        let drawn = FramePacket {
            scene,
            epoch,
            exports: Vec::new(),
            captures: Vec::new(),
            pool,
        };
        if self.keep_last {
            self.last = Some(drawn);
        } else {
            drawn.retire();
        }
        true
    }

    /// Whether the renderer has element captures waiting for their readback;
    /// delivers the finished ones without drawing.
    pub(crate) fn poll_captures(&mut self) -> bool {
        self.renderer.poll_pending_captures()
    }

    /// Whether a packet was drawn and kept ([`Self::keep_last`]).
    pub(crate) fn has_last(&self) -> bool {
        self.last.is_some()
    }

    /// Give the window back (to be dropped on its own thread) and drop the
    /// renderer and its swapchain.
    pub(crate) fn release(mut self) -> Option<Arc<winit::window::Window>> {
        let window = self.renderer.take_window();
        if let Some(pending) = self.pending.take() {
            pending.retire();
        }
        if let Some(last) = self.last.take() {
            last.retire();
        }
        drop(self);
        window
    }

    /// The inline driver's present: post, then draw at once. A frame that
    /// gets no swapchain image (minimized, occluded) is dropped with its
    /// captures, as before the core existed: the UI sends a new one.
    pub(crate) fn present(&mut self, packet: FramePacket) -> bool {
        self.post(packet);
        let presented = self.present_pending();
        if let Some(unpresented) = self.pending.take() {
            unpresented.retire();
        }
        presented
    }

    fn collect_feedback(&mut self) {
        let requests = RendererRequests {
            layers: self.renderer.take_rerecord_requests(),
            dead_pages: self.renderer.take_dead_page_requests(),
        };
        if !requests.is_empty() {
            self.feedback.push_back(FromCompositor::Rerecord(requests));
        }
    }

    /// Whether the window has feedback to read: it should draw again.
    pub(crate) fn has_feedback(&self) -> bool {
        !self.feedback.is_empty() || self.renderer.has_pending_requests()
    }

    /// Drain the feedback queue. Also takes requests the renderer posted
    /// outside a frame (a resize drops layer textures).
    pub(crate) fn take_requests(&mut self) -> RendererRequests {
        self.collect_feedback();
        let mut requests = RendererRequests::default();
        for message in self.feedback.drain(..) {
            match message {
                FromCompositor::Rerecord(more) => requests.append(more),
            }
        }
        requests
    }
}

/// The key a window's target is filed under.
pub(crate) type WindowKey = u64;

/// The one compositor core of a platform: every window's target, run by one
/// of two drivers.
///
/// - **Inline**: on the UI thread, which acquires, encodes and presents.
///   Tests, the web, Linux and macOS.
/// - **Threaded** (Windows, unless [`crate::compositor_thread`] says
///   otherwise): one thread, "UI compositor", owns every renderer and swapchain
///   ([`super::compositor_thread`]). The UI never waits on it except, for a
///   bounded time, at window close, renderer queries and shutdown.
#[derive(Clone)]
pub(crate) enum Compositor {
    Inline(Rc<RefCell<CompositorCore>>),
    Threaded(Arc<ThreadedCompositor>),
}

impl Default for Compositor {
    fn default() -> Self {
        Self::Inline(Default::default())
    }
}

#[derive(Default)]
pub(crate) struct CompositorCore {
    targets: FxHashMap<WindowKey, CompositorTarget>,
    next_key: WindowKey,
}

/// What the threaded compositor asks of the UI thread, from
/// [`Compositor::service`].
#[derive(Default)]
pub(crate) struct CompositorService {
    /// Windows to redraw: their frame was taken while the UI waited for it,
    /// or the renderer posted feedback.
    pub(crate) redraw: Vec<WindowKey>,
    /// Windows whose renderer was dropped (swapchain lost, or a compositor
    /// panic under `WGPUI_COMPOSITOR_PANIC=rebuild`): make a new one.
    pub(crate) need_renderer: Vec<WindowKey>,
}

impl Compositor {
    /// The driver the process asked for ([`crate::compositor_thread`]).
    /// `proxy` wakes the event loop for the threaded driver's feedback.
    pub(crate) fn new(proxy: &winit::event_loop::EventLoopProxy<super::dispatcher::CrossEvent>) -> Self {
        if crate::compositor_thread::enabled() {
            #[cfg(target_os = "windows")]
            match ThreadedCompositor::start(Some(proxy.clone())) {
                Ok(threaded) => {
                    log::info!("UI compositor: threaded driver");
                    return Self::Threaded(threaded);
                }
                Err(error) => log::error!("UI compositor thread not started, inline instead: {error}"),
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = proxy;
                log::warn!(
                    "WGPUI_COMPOSITOR_THREAD: the threaded compositor is Windows-only for now; inline"
                );
            }
        }
        Self::default()
    }

    pub(crate) fn is_threaded(&self) -> bool {
        matches!(self, Self::Threaded(_))
    }

    /// A key for a new window.
    pub(crate) fn new_key(&self) -> WindowKey {
        match self {
            Self::Inline(core) => {
                let mut core = core.borrow_mut();
                core.next_key += 1;
                core.next_key
            }
            Self::Threaded(threaded) => threaded.new_key(),
        }
    }

    /// Give `key` a renderer, replacing (and dropping first) any it had: a
    /// window holds one swapchain at a time. The threaded driver configures
    /// the swapchain on its own thread: pass a renderer from
    /// [`WgpuRenderer::new_unconfigured`] (or a configured one) there.
    pub(crate) fn set_renderer(&self, key: WindowKey, renderer: WgpuRenderer) {
        match self {
            Self::Inline(core) => {
                self.remove(key);
                core.borrow_mut()
                    .targets
                    .insert(key, CompositorTarget::new(renderer));
            }
            Self::Threaded(threaded) => threaded.add(key, renderer),
        }
    }

    /// Drop `key`'s renderer and swapchain. The threaded driver waits for
    /// that a bounded time ([`super::compositor_thread::CLOSE_WAIT`]).
    pub(crate) fn remove(&self, key: WindowKey) {
        match self {
            Self::Inline(core) => {
                let target = core.borrow_mut().targets.remove(&key);
                drop(target);
            }
            Self::Threaded(threaded) => threaded.remove(key),
        }
    }

    pub(crate) fn has_target(&self, key: WindowKey) -> bool {
        match self {
            Self::Inline(core) => core.borrow().targets.contains_key(&key),
            Self::Threaded(threaded) => threaded.has_target(key),
        }
    }

    /// Run `f` on `key`'s target, if it has one. Inline driver only; the
    /// threaded driver answers `None` (use [`Self::query`]).
    pub(crate) fn with_target<R>(
        &self,
        key: WindowKey,
        f: impl FnOnce(&mut CompositorTarget) -> R,
    ) -> Option<R> {
        match self {
            Self::Inline(core) => core.borrow_mut().targets.get_mut(&key).map(f),
            Self::Threaded(_) => None,
        }
    }

    /// Run `f` on `key`'s target and return its answer. The threaded driver
    /// runs it on its thread after drawing what is pending, and waits up to
    /// `wait` for it: `None` past that (or without a target).
    pub(crate) fn query<R: Send + 'static>(
        &self,
        key: WindowKey,
        wait: std::time::Duration,
        f: impl FnOnce(&mut CompositorTarget) -> R + Send + 'static,
    ) -> Option<R> {
        match self {
            Self::Inline(_) => self.with_target(key, f),
            Self::Threaded(threaded) => threaded.query(key, wait, f),
        }
    }

    /// Hand `key` a finished frame. Inline: drawn and presented now; returns
    /// whether the renderer has feedback (the window should draw again).
    /// Threaded: posted (replacing one not taken yet); feedback comes back
    /// through [`Self::service`], so this returns `false`.
    pub(crate) fn submit(&self, key: WindowKey, packet: FramePacket) -> bool {
        match self {
            Self::Inline(_) => self
                .with_target(key, |target| {
                    target.present(packet);
                    target.has_feedback()
                })
                .unwrap_or(false),
            Self::Threaded(threaded) => {
                threaded.post(key, packet);
                false
            }
        }
    }

    /// Whether the window may build a frame now: the compositor took the
    /// last one (credit pacing, design 5.6). Asking and getting `false`
    /// makes the compositor wake the window when it takes it. Inline: not
    /// while the swapchain waits to be tried again, so a busy GPU or an
    /// occluded surface does not cause repeated builds of invisible frames.
    pub(crate) fn frame_credit(&self, key: WindowKey) -> bool {
        match self {
            Self::Inline(_) => self
                .with_target(key, |target| target.renderer().inline_frame_due())
                .unwrap_or(true),
            Self::Threaded(threaded) => threaded.frame_credit(key),
        }
    }

    /// The window's client area is now `size`. Returns `false` when `key`
    /// has no renderer yet (the caller makes one).
    pub(crate) fn resize(&self, key: WindowKey, size: (u32, u32)) -> bool {
        match self {
            Self::Inline(_) => self
                .with_target(key, |target| {
                    target.renderer_mut().update_drawable_size(crate::Size {
                        width: crate::DevicePixels(size.0 as i32),
                        height: crate::DevicePixels(size.1 as i32),
                    });
                })
                .is_some(),
            Self::Threaded(threaded) => threaded.resize(key, size),
        }
    }

    /// A resize is being handled: draw nothing for `key` until
    /// [`Self::finish_resize`]. The inline driver draws on this thread anyway.
    pub(crate) fn begin_resize(&self, key: WindowKey) {
        if let Self::Threaded(threaded) = self {
            threaded.hold(key);
        }
    }

    /// Present the new size and its frame before returning.
    pub(crate) fn finish_resize(&self, key: WindowKey) {
        if let Self::Threaded(threaded) = self
            && !threaded.release_and_wait(key)
        {
            crate::render_stats::count("compositor: resize wait timed out");
        }
    }

    /// Whether `key`'s window shows the desktop through it
    /// ([`WgpuRenderer::set_transparent`]).
    #[cfg(target_os = "windows")]
    pub(crate) fn set_transparent(&self, key: WindowKey, transparent: bool) {
        match self {
            Self::Inline(_) => {
                self.with_target(key, |target| {
                    target.renderer_mut().set_transparent(transparent);
                });
            }
            Self::Threaded(threaded) => threaded.set_transparent(key, transparent),
        }
    }

    /// Whether the renderer's last frame did not complete or its swapchain
    /// changed, so the next draw cannot trust cached views. The threaded
    /// driver keeps an undrawn packet instead of dropping it, so it never
    /// asks (the window tracks its own resizes).
    pub(crate) fn needs_full_redraw(&self, key: WindowKey) -> bool {
        match self {
            Self::Inline(_) => self
                .with_target(key, |target| target.renderer().needs_full_redraw())
                .unwrap_or(false),
            Self::Threaded(_) => false,
        }
    }

    /// Drain `key`'s feedback.
    pub(crate) fn take_requests(&self, key: WindowKey) -> RendererRequests {
        match self {
            Self::Inline(_) => self
                .with_target(key, |target| target.take_requests())
                .unwrap_or_default(),
            Self::Threaded(threaded) => threaded.take_requests(key),
        }
    }

    /// For the threaded driver: what wakes the compositor when an external
    /// surface of `key`'s window has a new frame (it then draws the frame it
    /// holds again). `None` for the inline driver (the UI is woken instead).
    pub(crate) fn surface_waker(&self, key: WindowKey) -> Option<Arc<dyn Fn() + Send + Sync>> {
        match self {
            Self::Inline(_) => None,
            Self::Threaded(threaded) => Some(threaded.surface_waker(key)),
        }
    }

    /// An external surface of `key`'s window has a new frame. `true` when
    /// the compositor shows it without the UI (threaded driver).
    pub(crate) fn surface_frame(&self, key: WindowKey) -> bool {
        match self {
            Self::Inline(_) => false,
            Self::Threaded(threaded) => {
                threaded.surface_frame(key);
                true
            }
        }
    }

    /// For the UI thread, on [`super::dispatcher::CrossEvent::Compositor`]
    /// and once per event-loop pass: drop windows the compositor released,
    /// and say which windows to redraw or give a new renderer. Re-raises a
    /// compositor panic here (trade-off T5).
    pub(crate) fn service(&self) -> CompositorService {
        match self {
            Self::Inline(_) => CompositorService::default(),
            Self::Threaded(threaded) => threaded.service(),
        }
    }

    /// Stop the threaded driver, waiting a bounded time
    /// ([`super::compositor_thread::SHUTDOWN_WAIT`]).
    pub(crate) fn shutdown(&self) {
        if let Self::Threaded(threaded) = self {
            threaded.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_packet::FrameScene;
    use crate::platform::FrameCaptureRequest;
    use crate::platform::cross::{
        atlas::WgpuAtlas,
        render_context::{WgpuContext, WgpuOptions},
    };
    use crate::scene::PolychromeSprite;
    use crate::{
        AtlasKey, AtlasTile, Bounds, ContentMask, Corners, DevicePixels, ImageId, PlatformAtlas as _,
        RenderImageParams, ScaledPixels, point, size,
    };
    use std::sync::Arc;

    const SIDE: u32 = 32;

    /// What the threaded driver (step 3) moves to its thread must be able to
    /// go: a packet (its shared scene included) and a renderer.
    #[test]
    fn packets_and_renderers_can_move_to_a_compositor_thread() {
        fn send<T: Send>() {}
        fn sync<T: Sync>() {}
        send::<FramePacket>();
        sync::<crate::Scene>();
        send::<WgpuRenderer>();
        send::<crate::frame_packet::ScenePool>();
    }

    fn gpu() -> Option<Arc<WgpuContext>> {
        match WgpuContext::new(&WgpuOptions::default()) {
            Ok(context) => Some(Arc::new(context)),
            Err(_) => {
                eprintln!("no wgpu adapter; skipping");
                None
            }
        }
    }

    fn full() -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(SIDE as f32), ScaledPixels(SIDE as f32)),
        }
    }

    fn image(number: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(number),
            frame_index: 0,
        })
    }

    /// A solid 16x16 image tile.
    fn insert(atlas: &WgpuAtlas, number: usize, rgba: [u8; 4]) -> AtlasTile {
        atlas
            .get_or_insert_with(&image(number), &mut || {
                Ok(Some((
                    size(DevicePixels(16), DevicePixels(16)),
                    std::borrow::Cow::Owned(rgba.repeat(16 * 16)),
                )))
            })
            .unwrap()
            .unwrap()
    }

    /// A finished frame showing `tile` over the whole target.
    fn frame_showing(tile: AtlasTile) -> FrameScene {
        let mut scene = FrameScene::default();
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            grayscale: 0,
            opacity: 1.,
            bounds: full(),
            content_mask: ContentMask { bounds: full() },
            corner_radii: Corners::default(),
            tile,
        });
        scene.finish();
        scene
    }

    fn packet(frame: &FrameScene) -> FramePacket {
        FramePacket::new(frame, &[], Vec::new())
    }

    fn centre(target: &CompositorTarget) -> [u8; 4] {
        let pixels = target.renderer().read_back_frame();
        let index = ((SIDE / 2 * SIDE + SIDE / 2) * 4) as usize;
        pixels[index..index + 4].try_into().unwrap()
    }

    fn near(actual: [u8; 4], expected: [u8; 4]) -> bool {
        actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 3)
    }

    /// Step 2's exit test: a page emptied while a frame built before that is
    /// still drawn (the threaded compositor showing a new viewport frame under
    /// an unchanged UI) keeps its pixels and its index; a new tile goes to
    /// another page; a frame built after the removal reclaims it.
    #[test]
    fn a_page_emptied_under_an_older_frame_lives_until_a_newer_frame_is_adopted() {
        let Some(context) = gpu() else { return };
        let atlas = Arc::new(WgpuAtlas::new(context.clone()));
        let mut target = CompositorTarget::new(WgpuRenderer::new_headless(
            context.clone(),
            atlas.clone(),
            SIDE,
            SIDE,
        ))
        .keeping_last();
        const RED: [u8; 4] = [255, 0, 0, 255];
        const BLUE: [u8; 4] = [0, 0, 255, 255];

        let red = insert(&atlas, 1, RED);
        let old = frame_showing(red.clone());
        assert!(target.present(packet(&old)));
        assert!(near(centre(&target), RED), "setup: {:?}", centre(&target));

        // The UI drops the image: its page empties and retires.
        atlas.remove(&image(1));
        assert_eq!(atlas.retired_pages().len(), 1);
        assert!(atlas.try_texture_info(red.texture_id).is_some());
        // A new image never lands on the retired page or takes its index.
        let blue = insert(&atlas, 2, BLUE);
        assert_ne!(blue.texture_id, red.texture_id);

        // The older frame drawn again samples its own page, without error.
        let errors = context.device.push_error_scope(wgpu::ErrorFilter::Validation);
        assert!(target.present(packet(&old)));
        assert!(pollster::block_on(errors.pop()).is_none());
        assert!(near(centre(&target), RED), "older frame: {:?}", centre(&target));
        assert_eq!(atlas.retired_pages().len(), 1, "an older frame reclaims nothing");

        // A frame built after the removal is adopted: the page goes.
        let new = frame_showing(blue);
        let errors = context.device.push_error_scope(wgpu::ErrorFilter::Validation);
        assert!(target.present(packet(&new)));
        assert!(pollster::block_on(errors.pop()).is_none());
        assert!(near(centre(&target), BLUE), "newer frame: {:?}", centre(&target));
        assert!(atlas.retired_pages().is_empty());
        assert!(atlas.try_texture_info(red.texture_id).is_none());
    }

    /// Random inserts and removals while the compositor redraws the frame it
    /// holds (new viewport frames under a UI that has moved on): never a
    /// validation error, the held frame keeps its pixels, and every new frame
    /// shows its own tile even when it lands on a recycled page index.
    #[test]
    fn random_atlas_churn_against_a_delayed_compositor_draws_each_frame_right() {
        let Some(context) = gpu() else { return };
        let atlas = Arc::new(WgpuAtlas::new(context.clone()));
        let mut target = CompositorTarget::new(WgpuRenderer::new_headless(
            context.clone(),
            atlas.clone(),
            SIDE,
            SIDE,
        ))
        .keeping_last();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..40usize {
            // Big enough that most images need a page of their own.
            let colour = [(next() % 200) as u8 + 40, (step * 5) as u8, 90, 255];
            let tile = atlas
                .get_or_insert_with(&image(1000 + step), &mut || {
                    Ok(Some((
                        size(DevicePixels(600), DevicePixels(600)),
                        std::borrow::Cow::Owned(colour.repeat(600 * 600)),
                    )))
                })
                .unwrap()
                .unwrap();
            let frame = frame_showing(tile);
            let errors = context.device.push_error_scope(wgpu::ErrorFilter::Validation);
            assert!(target.present(packet(&frame)));
            assert!(near(centre(&target), colour), "step {step}: {:?} vs {colour:?}", centre(&target));
            // The UI drops this image and sometimes an older one, then the
            // compositor shows the frame it holds again.
            if next() % 2 == 0 {
                atlas.remove(&image(1000 + step));
            }
            if step >= 3 && next() % 3 == 0 {
                atlas.remove(&image(1000 + step - 3));
            }
            for _ in 0..2 {
                assert!(target.present(packet(&frame)));
                assert!(
                    near(centre(&target), colour),
                    "step {step}, held frame: {:?} vs {colour:?}",
                    centre(&target)
                );
            }
            assert!(pollster::block_on(errors.pop()).is_none(), "step {step}");
        }
    }

    /// Captures asked of a packet the compositor never drew are answered by
    /// the one that replaced it.
    #[test]
    fn a_superseded_packets_captures_are_answered_by_its_replacement() {
        let Some(context) = gpu() else { return };
        let atlas = Arc::new(WgpuAtlas::new(context.clone()));
        let mut target = CompositorTarget::new(WgpuRenderer::new_headless(
            context.clone(),
            atlas.clone(),
            SIDE,
            SIDE,
        ));
        let tile = insert(&atlas, 7, [0, 255, 0, 255]);
        let frame = frame_showing(tile);
        // A capture copies what is on screen when its frame starts.
        assert!(target.present(packet(&frame)));
        let mut receivers = Vec::new();
        for _ in 0..2 {
            let (completion, receiver) = futures::channel::oneshot::channel();
            receivers.push(receiver);
            target.post(FramePacket::new(
                &frame,
                &[],
                vec![FrameCaptureRequest {
                    bounds: Bounds {
                        origin: point(crate::px(12.), crate::px(12.)),
                        size: size(crate::px(4.), crate::px(4.)),
                    },
                    scale_factor: 1.,
                    size: size(4, 4),
                    completion,
                }],
            ));
        }
        assert!(target.present_pending());
        context
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        // The next frame harvests mapped captures.
        assert!(target.present(packet(&frame)));
        for mut receiver in receivers {
            let capture = receiver.try_recv().expect("not cancelled").expect("delivered");
            assert_eq!((capture.width, capture.height), (4, 4));
            let pixel: [u8; 4] = capture.rgba[..4].try_into().unwrap();
            assert!(near(pixel, [0, 255, 0, 255]), "captured {pixel:?}");
        }
    }
}
