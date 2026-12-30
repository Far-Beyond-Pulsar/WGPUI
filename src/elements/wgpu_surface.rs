use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

use futures::channel::oneshot;
use refineable::Refineable as _;

use crate::{
    App, Bounds, Element, ElementId, EntityId, GlobalElementId, InspectorElementId, IntoElement, LayoutId,
    MouseButton, Pixels, Style, StyleRefinement, Styled, Window,
    platform::cross::surface_registry::{SurfaceId, SurfaceRegistry},
};

/// Color conversion applied while compositing an external WGPU surface.
///
/// The default surface API uses [`Self::None`] for backwards compatibility.
/// Consumers rendering linear color data into an sRGB surface can opt into
/// [`Self::LinearToSrgb`] when the GPUI window target is non-sRGB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SurfaceColorConversion {
    #[default]
    None,
    LinearToSrgb,
}

/// Inner state shared across clones of `WgpuSurfaceHandle`.
/// When the last clone is dropped, the surface is removed from the registry.
struct WgpuSurfaceHandleInner {
    surface_id: SurfaceId,
    registry: Arc<SurfaceRegistry>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    present_trigger: Arc<dyn Fn() + Send + Sync>,
    /// Device-level guard shared with the renderer. See
    /// `WgpuContext::gpu_submit_lock`'s doc comment for the full mechanism.
    gpu_submit_lock: Arc<parking_lot::RwLock<()>>,
    /// Set when `device` is lost. See [`WgpuSurfaceHandle::is_device_lost`].
    device_lost: Arc<AtomicBool>,
    size: Mutex<(u32, u32)>,
    pending_resize: Mutex<Option<(u32, u32)>>,
    deferred_resize: Mutex<Option<(u32, u32)>>,
    is_resizing: AtomicBool,
    /// The views to paint again once the running resize ends.
    resize_waiters: Mutex<Vec<(EntityId, oneshot::Sender<()>)>>,
    format: wgpu::TextureFormat,
    color_conversion: SurfaceColorConversion,
}

impl WgpuSurfaceHandleInner {
    fn wake_resize_waiters(&self) {
        for (_, waiter) in self.resize_waiters.lock().unwrap().drain(..) {
            // A closed window no longer waits.
            waiter.send(()).ok();
        }
    }
}

impl Drop for WgpuSurfaceHandleInner {
    fn drop(&mut self) {
        self.registry.remove(self.surface_id);
    }
}

/// A handle to a triple-buffered WGPU surface that perfectly emulates a Winit window.
///
/// External render threads use this to render continuously at their own pace:
/// 1. Get the back buffer with [`back_buffer_view()`](Self::back_buffer_view)
/// 2. Render to it
/// 3. Call [`present()`](Self::present) to swap buffers (non-blocking)
/// 4. Repeat immediately - no waiting required
///
/// The GPUI compositor runs independently, sampling the latest frame whenever it renders.
/// Frame drops and repeats are handled gracefully.
///
/// All rendering stays on the GPU — buffer swaps are atomic pointer swaps (no copy),
/// and the renderer samples textures directly in the shader.
///
/// This handle is `Clone + Send + Sync`.
#[derive(Clone)]
pub struct WgpuSurfaceHandle {
    inner: Arc<WgpuSurfaceHandleInner>,
}

impl WgpuSurfaceHandle {
    /// Ask the UI thread to redraw this surface's window.
    ///
    /// Always goes through the event-loop proxy (`present_trigger`), which the
    /// UI thread turns into `request_redraw()` if the window still exists.
    /// Render threads must not call `winit::Window::request_redraw()`
    /// directly: on X11 it is `redraw_sender.send(..).unwrap()`, so once the
    /// event loop has closed (shutdown, or the X connection dying) the next
    /// frame panics the render thread with `EventLoopClosed`. The proxy send
    /// just fails quietly in that case.
    fn wake_ui_thread(&self) {
        (self.inner.present_trigger)();
    }

    pub(crate) fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        surface_id: SurfaceId,
        registry: Arc<SurfaceRegistry>,
        present_trigger: Arc<dyn Fn() + Send + Sync>,
        gpu_submit_lock: Arc<parking_lot::RwLock<()>>,
        device_lost: Arc<AtomicBool>,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        color_conversion: SurfaceColorConversion,
    ) -> Self {
        Self {
            inner: Arc::new(WgpuSurfaceHandleInner {
                surface_id,
                registry,
                device,
                queue,
                present_trigger,
                gpu_submit_lock,
                device_lost,
                size: Mutex::new((width, height)),
                pending_resize: Mutex::new(None),
                deferred_resize: Mutex::new(None),
                is_resizing: AtomicBool::new(false),
                resize_waiters: Mutex::new(Vec::new()),
                format,
                color_conversion,
            }),
        }
    }

    /// The wgpu `Device` for creating GPU resources and command encoders.
    pub fn device(&self) -> &wgpu::Device {
        &self.inner.device
    }

    /// The wgpu `Queue` for submitting command buffers.
    pub fn queue(&self) -> &wgpu::Queue {
        &self.inner.queue
    }

    /// Whether this surface's device was lost (a driver reset, a removed
    /// GPU). A handle stays on the device it was made on: once it is lost,
    /// drop the handle and everything made on its device, and ask the window
    /// for a new surface. The window rebuilds itself on a new device and
    /// re-renders every view when one is ready; a surface asked for before
    /// that is on the lost device too, so check again.
    pub fn is_device_lost(&self) -> bool {
        self.inner.device_lost.load(Ordering::Acquire)
    }

    /// The flag behind [`Self::is_device_lost`], for code that watches the
    /// device itself. The window owns the device's lost and error callbacks
    /// (a device has one slot for each), so read the loss from here instead
    /// of installing them.
    pub fn device_lost_flag(&self) -> Arc<AtomicBool> {
        self.inner.device_lost.clone()
    }

    /// Acquire permission to submit GPU work on this surface's device.
    ///
    /// **External render threads must hold this across encoding, `queue.submit()`
    /// and present.** The device and queue handed out by [`device()`](Self::device)
    /// and [`queue()`](Self::queue) are shared with the compositor, and
    /// `Surface::configure` (window resize) must observe an idle queue — wgpu
    /// aborts the process with `GpuWaitTimeout` if anything submits while it waits.
    ///
    /// This is a **read** guard: any number of surfaces may hold one simultaneously
    /// and none of them block each other, so each render thread keeps its own frame
    /// pacing. Only a resize takes the exclusive side, and only for as long as the
    /// swapchain takes to reconfigure.
    ///
    /// # Example
    /// ```no_run
    /// loop {
    ///     let guard = surface.submit_guard();
    ///     let (view, (w, h)) = surface.back_view_with_size()?;
    ///     // ... encode and submit ...
    ///     surface.present_synced_silent(submission_idx);
    ///     drop(guard);
    /// }
    /// ```
    pub fn submit_guard(&self) -> parking_lot::RwLockReadGuard<'_, ()> {
        self.inner.gpu_submit_lock.read()
    }

    /// The lock behind [`submit_guard`](Self::submit_guard), for GPU work on
    /// this device that has no surface of its own: read it to submit, write
    /// it to have the queue to yourself among those that do.
    pub fn submit_lock(&self) -> Arc<parking_lot::RwLock<()>> {
        self.inner.gpu_submit_lock.clone()
    }

    /// Non-blocking variant for UI paint callbacks. A paint callback must
    /// never wait behind surface reconfiguration: both can be driven by the
    /// compositor, and waiting here can self-deadlock the window. Skipping
    /// this paint is safe because the next invalidation will retry it.
    pub fn try_submit_guard(&self) -> Option<parking_lot::RwLockReadGuard<'_, ()>> {
        self.inner.gpu_submit_lock.try_read()
    }

    /// Get a `TextureView` of the back buffer for use as a render target.
    /// Render into this, then call [`present()`](Self::present).
    pub fn back_buffer_view(&self) -> Option<wgpu::TextureView> {
        self.inner.registry.back_view(self.inner.surface_id)
    }

    /// Atomically obtain the back buffer view _and_ its pixel dimensions.
    /// This avoids races where the surface is resized between separate calls
    /// to `back_buffer_view()` and `.size()`.
    pub fn back_view_with_size(&self) -> Option<(wgpu::TextureView, (u32, u32))> {
        self.inner
            .registry
            .lock_and_get_back_with_size(self.inner.surface_id)
    }

    /// Present the rendered frame with GPU synchronization (recommended).
    ///
    /// This atomically swaps the rendering and ready buffers, making your newly
    /// rendered frame available to the compositor, and triggers a window redraw request.
    ///
    /// The `submission_index` parameter (returned by `queue.submit()`) allows the
    /// compositor to poll the GPU and ensure rendering is complete before sampling
    /// the texture. This prevents visual artifacts from reading incomplete frames.
    ///
    /// **Returns immediately** - external threads can continue rendering the next
    /// frame without waiting for the compositor. This is the key difference from
    /// traditional blocking present models.
    ///
    /// # Example
    /// ```no_run
    /// // Render to the back buffer
    /// let view = surface.back_buffer_view()?;
    /// // ... encode commands ...
    /// let submission_idx = queue.submit([encoder.finish()]);
    /// drop(view);
    ///
    /// // Present with GPU sync
    /// surface.present_synced(submission_idx);
    /// ```
    pub fn present_synced(&self, submission_index: Option<wgpu::SubmissionIndex>) {
        // Atomically swap rendering ↔ ready buffers with GPU sync
        self.inner
            .registry
            .swap_rendering_ready(self.inner.surface_id, submission_index);

        // Track that this surface has new content to be composited
        self.inner
            .registry
            .set_redraw_pending(self.inner.surface_id);

        self.wake_ui_thread();

        // Return immediately - no blocking
    }

    /// Swap the rendered frame into the ready slot with GPU synchronization, but
    /// without requesting a window redraw or marking the surface as needing one.
    ///
    /// Use this when the GPUI draw cycle already runs continuously (the element's
    /// view calls [`Window::request_animation_frame`]) and therefore drives
    /// compositing itself. The compositor promotes this frame to `display` on its
    /// next pass over the element.
    ///
    /// Prefer this over [`present_synced()`](Self::present_synced) for render
    /// threads embedded in a live GPUI view: `present_synced` drives repaints from
    /// the render thread, which forces a full window refresh per presented frame.
    pub fn present_synced_silent(&self, submission_index: Option<wgpu::SubmissionIndex>) {
        self.inner
            .registry
            .swap_rendering_ready(self.inner.surface_id, submission_index);
    }

    /// Wake the UI thread so it runs a frame now, without marking this surface as
    /// having a pending direct-blit redraw.
    ///
    /// Pair with [`present_synced_silent`](Self::present_synced_silent): the silent
    /// present publishes the texture but, on its own, leaves the event loop asleep
    /// until its next idle poll (4 ms), so a published frame waited a variable time
    /// before the UI thread even looked at it, and two Helio frames could land
    /// inside one UI frame. This wakes the loop immediately.
    ///
    /// Unlike [`present_synced`](Self::present_synced) this does **not** call
    /// `set_redraw_pending`, so the resulting redraw takes the normal path (the
    /// per-frame pump sees the new frame and refreshes) rather than attempting the
    /// fast direct blit, and a missed blit can never force a full `Window::refresh`.
    /// Redraw requests coalesce, so calling this every frame is cheap.
    pub fn request_frame(&self) {
        self.wake_ui_thread();
    }

    /// Present the rendered frame without GPU synchronization (deprecated).
    ///
    /// **DEPRECATED**: Use [`present_synced()`](Self::present_synced) instead for proper
    /// GPU synchronization. This method may cause visual artifacts if the compositor
    /// samples the texture before GPU rendering is complete.
    ///
    /// This method exists for backward compatibility only.
    #[deprecated(note = "Use present_synced() for proper GPU synchronization")]
    pub fn present(&self) {
        // Atomically swap rendering ↔ ready buffers (no GPU sync)
        self.inner
            .registry
            .swap_rendering_ready_no_sync(self.inner.surface_id);

        // Track that this surface has new content to be composited
        self.inner
            .registry
            .set_redraw_pending(self.inner.surface_id);

        self.wake_ui_thread();

        // Return immediately - no blocking
    }

    /// Silently swap the rendered buffer to the ready slot without triggering any
    /// redraw request or setting `redraw_pending`.
    ///
    /// Use this when the GPUI draw cycle (via `window.request_animation_frame()`) drives
    /// the compositor instead of the fast-blit path.  The compositor will pick up the
    /// latest ready buffer the next time it paints the `WgpuSurface` element.
    pub fn swap_buffers(&self) {
        self.inner
            .registry
            .swap_rendering_ready_no_sync(self.inner.surface_id);
    }

    /// True if a frame published by [`present_synced`](Self::present_synced) or
    /// [`present_synced_silent`](Self::present_synced_silent) has not been
    /// composited yet.
    ///
    /// A producer need not wait for it: the next frame replaces one not taken,
    /// so an external render thread can run at its own rate, bounded by how
    /// many of its frames the GPU still works on (`Queue::on_submitted_work_done`).
    /// One that wants to draw only what will be shown skips while this is true.
    pub fn has_unconsumed_frame(&self) -> bool {
        self.inner.registry.has_unconsumed_frame(self.inner.surface_id)
    }

    /// Current size in device pixels.
    pub fn size(&self) -> (u32, u32) {
        *self.inner.size.lock().unwrap()
    }

    /// The texture format used by this surface's buffers.
    pub fn format(&self) -> wgpu::TextureFormat {
        self.inner.format
    }

    /// Color conversion requested for this surface during GPUI composition.
    pub fn color_conversion(&self) -> SurfaceColorConversion {
        self.inner.color_conversion
    }

    /// Returns true if a resize is pending, deferred, or currently in progress.
    pub fn is_resize_pending(&self) -> bool {
        if self.inner.is_resizing.load(Ordering::Acquire) {
            return true;
        }
        if self.inner.pending_resize.lock().unwrap().is_some() {
            return true;
        }
        self.inner.deferred_resize.lock().unwrap().is_some()
    }

    /// Defer a resize until a later time, without starting texture reallocation yet.
    /// Returns whether none was deferred before.
    pub fn defer_resize(&self, width: u32, height: u32) -> bool {
        let mut deferred = self.inner.deferred_resize.lock().unwrap();
        deferred.replace((width, height)).is_none()
    }

    /// Take any deferred resize request, returning the target size.
    pub fn take_deferred_resize(&self) -> Option<(u32, u32)> {
        self.inner.deferred_resize.lock().unwrap().take()
    }

    /// Drop any queued-but-not-yet-started pending resize so the background
    /// realloc thread exits after its current operation without resizing to a
    /// now-stale size. The surface stays at its current committed size and the
    /// compositor keeps showing the stretched frame.
    pub fn cancel_pending_resize(&self) {
        *self.inner.pending_resize.lock().unwrap() = None;
    }

    /// The `SurfaceId` for this handle (used internally by the element).
    pub(crate) fn id(&self) -> SurfaceId {
        self.inner.surface_id
    }

    /// Resize the surface's triple buffers. Called by the element when bounds change.
    pub(crate) fn resize(&self, width: u32, height: u32) {
        let mut size = self.inner.size.lock().unwrap();
        if size.0 == width && size.1 == height {
            return;
        }
        self.inner
            .registry
            .resize(&self.inner.device, self.inner.surface_id, width, height);
        *size = (width, height);
    }

    /// Schedule the surface resize in a background thread.
    ///
    /// The current surface contents remain available while the new textures are
    /// allocated, preventing UI stalls during panel resize.
    pub fn request_resize(&self, width: u32, height: u32) {
        let current_size = self.size();
        if current_size == (width, height) {
            self.inner.wake_resize_waiters();
            return;
        }

        {
            let mut pending = self.inner.pending_resize.lock().unwrap();
            if pending.map_or(false, |pending_size| pending_size == (width, height)) {
                return;
            }
            *pending = Some((width, height));
        }

        if self
            .inner
            .is_resizing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let inner = self.inner.clone();

            #[cfg(not(target_family = "wasm"))]
            std::thread::spawn(move || {
                let registry = inner.registry.clone();
                let device = inner.device.clone();
                let surface_id = inner.surface_id;

                loop {
                    let target = {
                        let mut pending = inner.pending_resize.lock().unwrap();
                        pending.take()
                    };

                    let (width, height) = match target {
                        Some(size) => size,
                        None => {
                            inner.is_resizing.store(false, Ordering::Release);
                            if inner.pending_resize.lock().unwrap().is_some() {
                                // A new resize request arrived after we last checked.
                                if inner.is_resizing.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                                    continue;
                                }
                            }
                            inner.wake_resize_waiters();
                            break;
                        }
                    };

                    while !registry.resize(&device, surface_id, width, height) {
                        std::thread::sleep(std::time::Duration::from_millis(8));
                    }

                    let mut size = inner.size.lock().unwrap();
                    *size = (width, height);
                }
            });

            #[cfg(target_family = "wasm")]
            {
                // On WASM, resize synchronously (no background threads)
                let (width, height) = inner.pending_resize.lock().unwrap().take().unwrap_or_default();
                if width > 0 && height > 0 {
                    inner.registry.resize(&inner.device, inner.surface_id, width, height);
                    let mut size = inner.size.lock().unwrap();
                    *size = (width, height);
                }
                inner.is_resizing.store(false, Ordering::Release);
                inner.wake_resize_waiters();
            }
        }
    }
}

/// Paint `view` again once the resize about to be requested on `handle` ends.
/// The new buffers are blank, and a view that draws only when it renders would
/// not draw into them by itself.
fn repaint_when_resized(handle: &WgpuSurfaceHandle, view: EntityId, window: &Window, cx: &App) {
    let resized = {
        let mut waiters = handle.inner.resize_waiters.lock().unwrap();
        if waiters.iter().any(|(waiting, _)| *waiting == view) {
            return;
        }
        let (sender, receiver) = oneshot::channel();
        waiters.push((view, sender));
        receiver
    };
    window
        .spawn(cx, async move |cx| {
            // Neither a dropped surface nor a closed window has anything to paint.
            if resized.await.is_ok() {
                cx.update(|_, cx| cx.notify(view)).ok();
            }
        })
        .detach();
}

/// Paint `view` again once nothing holds back `handle`'s deferred resize: the
/// end of a resize paints nothing by itself, and only a prepaint applies it.
fn repaint_when_released(handle: WgpuSurfaceHandle, view: EntityId, window: &Window) {
    window.on_next_frame(move |window, cx| {
        if window.pressed_mouse_button() == Some(MouseButton::Left) || window.is_window_resizing() {
            repaint_when_released(handle, view, window);
        } else if handle.take_deferred_resize().is_some() {
            cx.notify(view);
        }
    });
}

/// Create a `WgpuSurface` element from an existing handle.
pub fn wgpu_surface(handle: WgpuSurfaceHandle) -> WgpuSurface {
    WgpuSurface {
        handle,
        style: StyleRefinement::default(),
        on_resize: None,
        defer_resize_until_mouse_up: false,
        mirror: false,
    }
}

/// An element that displays content rendered externally via WGPU.
///
/// Acts as a drop-in replacement for a Winit window - external render threads
/// can render continuously at their own pace while GPUI composites around them.
///
/// On the WGPU platform, the renderer composites the surface's display buffer
/// texture directly (GPU → GPU, no copies). On other platforms this renders
/// as a fallback colored box.
pub struct WgpuSurface {
    handle: WgpuSurfaceHandle,
    style: StyleRefinement,
    on_resize: Option<Box<dyn Fn(u32, u32, &WgpuSurfaceHandle) + 'static>>,
    defer_resize_until_mouse_up: bool,
    mirror: bool,
}

impl WgpuSurface {
    /// Register a callback invoked when the element's layout bounds change.
    /// The surface textures are automatically resized; use this to recreate
    /// any external resources that depend on the size.
    pub fn on_resize(
        mut self,
        callback: impl Fn(u32, u32, &WgpuSurfaceHandle) + 'static,
    ) -> Self {
        self.on_resize = Some(Box::new(callback));
        self
    }

    /// Show the surface scaled to this element without ever resizing it, for a
    /// second view of a surface another element sizes (a thumbnail of a
    /// viewport). Two elements that both size one surface reallocate it on
    /// every frame.
    pub fn mirror(mut self) -> Self {
        self.mirror = true;
        self
    }

    /// Enable deferred resize until left mouse release.
    pub fn defer_resize_until_mouse_up(mut self, enabled: bool) -> Self {
        self.defer_resize_until_mouse_up = enabled;
        self
    }
}

impl Element for WgpuSurface {
    type RequestLayoutState = Style;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if self.mirror {
            return;
        }
        // Compute pixel size accounting for scale factor
        let scale = window.scale_factor();
        let pixel_w = (bounds.size.width.0 * scale).round() as u32;
        let pixel_h = (bounds.size.height.0 * scale).round() as u32;

        let (cur_w, cur_h) = self.handle.size();
        let left_pressed = window.pressed_mouse_button() == Some(MouseButton::Left);
        let window_resizing = window.is_window_resizing();

        let resized = (pixel_w, pixel_h) != (cur_w, cur_h);
        let held = self.defer_resize_until_mouse_up && (left_pressed || window_resizing);

        if resized && held {
            // If a realloc was in flight from a previous flush, cancel the
            // pending target so the bg thread exits without completing a
            // now-stale resize. The compositor keeps showing the stretched frame.
            if self.handle.inner.is_resizing.load(Ordering::Acquire) {
                self.handle.cancel_pending_resize();
            }
            if self.handle.defer_resize(pixel_w, pixel_h) {
                repaint_when_released(self.handle.clone(), window.current_view(), window);
            }
        } else {
            // A size put off earlier is older than the element's own.
            self.handle.take_deferred_resize();
            if resized {
                repaint_when_resized(&self.handle, window.current_view(), window, cx);
                self.handle.request_resize(pixel_w, pixel_h);
                if let Some(cb) = &self.on_resize {
                    cb(pixel_w, pixel_h, &self.handle);
                }
            }
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        style.paint(bounds, window, cx, |window, _cx| {
            window.paint_wgpu_surface(bounds, self.handle.id());
        });
    }
}

impl IntoElement for WgpuSurface {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Styled for WgpuSurface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

#[cfg(test)]
mod device_loss_tests {
    use crate::{
        Context, IntoElement, ParentElement, Render, Styled, TestAppContext, WgpuSurfaceHandle,
        Window, div,
    };

    /// Holds a surface the way an editor viewport does: one on a lost device
    /// is dropped, and one asked for before the window has a new device
    /// (also on the lost one) is not kept.
    #[derive(Default)]
    struct Viewport {
        surface: Option<WgpuSurfaceHandle>,
        renders: usize,
    }

    impl Render for Viewport {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            if self
                .surface
                .as_ref()
                .is_some_and(WgpuSurfaceHandle::is_device_lost)
            {
                self.surface = None;
            }
            if self.surface.is_none() {
                self.surface = window
                    .create_wgpu_surface(64, 64, wgpu::TextureFormat::Rgba8UnormSrgb)
                    .filter(|surface| !surface.is_device_lost());
            }
            div()
                .size_full()
                .children(self.surface.clone().map(super::wgpu_surface))
        }
    }

    #[crate::test]
    fn a_view_rebuilds_its_surface_on_the_new_device_after_a_loss(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Viewport::default());
        if !cx.update(|window, _| window.use_test_gpu_device()) {
            return; // No GPU adapter here.
        }
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let first = view.read_with(cx, |view, _| view.surface.clone());
        let first = first.expect("a surface on the test device");
        assert!(!first.is_device_lost());

        assert!(cx.update(|window, _| window.lose_test_gpu_device()));
        assert!(first.is_device_lost(), "a surface reports its device lost");
        let renders = view.read_with(cx, |view, _| view.renders);
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(
                view.renders > renders,
                "the view rendered while the device was lost"
            );
            assert!(
                view.surface.is_none(),
                "no surface is kept until the window has a new device"
            );
        });

        assert!(cx.update(|window, cx| window.replace_test_gpu_device(cx)));
        cx.run_until_parked();
        let second = view.read_with(cx, |view, _| view.surface.clone());
        let second = second.expect("a surface on the new device after the window moves");
        assert!(!second.is_device_lost());
        // Devices from separate wgpu instances can compare equal by id, so
        // tell them apart by their loss flags, one per device.
        assert!(
            !std::sync::Arc::ptr_eq(&second.device_lost_flag(), &first.device_lost_flag()),
            "the new surface is on the new device"
        );
    }
}

#[cfg(test)]
mod resize_tests {
    use crate::{
        AppContext as _, Context, Entity, IntoElement, ParentElement, Pixels, Render, Size, Styled,
        TestAppContext, VisualTestContext, WgpuSurfaceHandle, Window, div, px, size,
    };

    /// A cached viewport, as the editor's: nothing paints it but itself.
    struct Viewport(WgpuSurfaceHandle);

    impl Render for Viewport {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            super::wgpu_surface(self.0.clone())
                .defer_resize_until_mouse_up(true)
                .size_full()
        }
    }

    #[derive(Default)]
    struct Root(Option<Entity<Viewport>>);

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().children(self.0.clone())
        }
    }

    fn resize(cx: &mut VisualTestContext, to: Size<Pixels>) {
        cx.simulate_resize(to);
        cx.run_until_parked();
    }

    /// The resize is over: the platform's next frames, without an input or a
    /// repaint asked for from outside.
    fn finish_resizing(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.resizing_window.set(false));
        for _ in 0..3 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
    }

    fn wait_for_size(surface: &WgpuSurfaceHandle, expected: (u32, u32)) {
        let started = std::time::Instant::now();
        while surface.is_resize_pending() && started.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(surface.size(), expected);
    }

    struct Mirrored(WgpuSurfaceHandle);

    impl Render for Mirrored {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(super::wgpu_surface(self.0.clone()).w(px(200.)).h(px(100.)))
                .child(super::wgpu_surface(self.0.clone()).mirror().w(px(40.)).h(px(20.)))
        }
    }

    #[crate::test]
    fn a_mirror_shows_a_surface_without_resizing_it(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Root::default());
        if !cx.update(|window, _| window.use_test_gpu_device()) {
            return; // No GPU adapter here.
        }
        let (surface, scale) = cx.update(|window, _| {
            let surface = window
                .create_wgpu_surface(64, 64, wgpu::TextureFormat::Rgba8UnormSrgb)
                .expect("a surface on the test device");
            (surface, window.scale_factor())
        });
        let shown = surface.clone();
        let (_, cx) = cx.add_window_view(|_, _| Mirrored(shown));
        cx.run_until_parked();
        wait_for_size(
            &surface,
            ((200. * scale).round() as u32, (100. * scale).round() as u32),
        );
    }

    #[crate::test]
    fn a_surface_takes_the_size_its_window_ends_at(cx: &mut TestAppContext) {
        let (root, cx) = cx.add_window_view(|_, _| Root::default());
        if !cx.update(|window, _| window.use_test_gpu_device()) {
            return; // No GPU adapter here.
        }
        let pixels = |cx: &mut VisualTestContext, of: Size<Pixels>| {
            let scale = cx.update(|window, _| window.scale_factor());
            (
                (of.width.0 * scale).round() as u32,
                (of.height.0 * scale).round() as u32,
            )
        };
        let (large, small) = (size(px(800.), px(600.)), size(px(300.), px(200.)));
        let (large_pixels, small_pixels) = (pixels(cx, large), pixels(cx, small));
        resize(cx, large);
        finish_resizing(cx);
        let surface = cx.update(|window, _| {
            window
                .create_wgpu_surface(
                    large_pixels.0,
                    large_pixels.1,
                    wgpu::TextureFormat::Rgba8UnormSrgb,
                )
                .expect("a surface on the test device")
        });
        root.update(cx, |root, cx| {
            root.0 = Some(cx.new(|_| Viewport(surface.clone())));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(surface.size(), large_pixels);

        resize(cx, small);
        assert_eq!(surface.size(), large_pixels, "held back while resizing");
        finish_resizing(cx);
        wait_for_size(&surface, small_pixels);

        // Out and back again: the size in between is not taken afterwards.
        resize(cx, large);
        resize(cx, small);
        finish_resizing(cx);
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        wait_for_size(&surface, small_pixels);
    }

    /// Draws into its surface only when rendered, as an asset viewer does.
    struct DrawsWhenRendered {
        surface: WgpuSurfaceHandle,
        drawn_at: Option<(u32, u32)>,
    }

    impl Render for DrawsWhenRendered {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.drawn_at = Some(self.surface.size());
            self.surface.swap_buffers();
            super::wgpu_surface(self.surface.clone()).size_full()
        }
    }

    #[crate::test]
    fn a_view_paints_again_once_its_surface_was_resized(cx: &mut TestAppContext) {
        let (root, cx) = cx.add_window_view(|_, _| Root::default());
        if !cx.update(|window, _| window.use_test_gpu_device()) {
            return; // No GPU adapter here.
        }
        let surface = cx.update(|window, _| {
            window
                .create_wgpu_surface(64, 64, wgpu::TextureFormat::Rgba8UnormSrgb)
                .expect("a surface on the test device")
        });
        drop(root);
        let shown = surface.clone();
        let (view, cx) = cx.add_window_view(|_, _| DrawsWhenRendered {
            surface: shown,
            drawn_at: None,
        });
        cx.run_until_parked();
        let started = std::time::Instant::now();
        while surface.is_resize_pending() && started.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_ne!(surface.size(), (64, 64), "the element resizes the surface");
        for _ in 0..3 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.drawn_at),
            Some(surface.size()),
            "nothing drew into the resized surface, so it stays empty"
        );
    }
}
