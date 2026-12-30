use crate::{
    platform::cross::{
        atlas::WgpuAtlas,
        compositor::{Compositor, CompositorTarget, WindowKey},
        dispatcher::CrossEvent,
        platform::CrossDisplay,
        render_context::WgpuContext,
        renderer::WgpuRenderer,
        resize_detector::ResizeDetector,
    },
    Bounds, Capslock, Decorations, Modifiers, Pixels, PlatformInputHandler, PlatformWindow, Point,
    ResizeEdge, Size, WgpuSurfaceHandle, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds,
};
use anyhow::Context as _;
use std::{
    cell::{Cell, OnceCell, RefCell},
    sync::Arc,
};
use winit::event_loop::EventLoopProxy;
#[cfg(target_os = "windows")]
use winit::platform::windows::{BackdropType, WindowExtWindows};

#[derive(Clone)]
pub struct CrossWindow(pub(crate) Arc<CrossWindowInner>);

pub(crate) struct CrossWindowInner {
    /// Declared before the window, so it is torn down while the window exists.
    #[cfg(target_os = "windows")]
    pub(crate) touchpad: RefCell<Option<super::windows_touchpad::Touchpad>>,
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub(crate) accessibility: RefCell<Option<accesskit_winit::Adapter>>,
    pub(crate) winit_window: OnceCell<Arc<winit::window::Window>>,
    /// Owns this window's renderer and swapchain, filed under
    /// `compositor_key`. No renderer until the window has a size, and while a
    /// lost device's replacement could not be made yet.
    pub(crate) compositor: Compositor,
    pub(crate) compositor_key: WindowKey,
    /// Replaced, with the renderer and the atlas's pages, when the device is
    /// lost ([`CrossWindow::rebuild_on`]).
    pub(crate) wgpu_context: RefCell<Arc<WgpuContext>>,
    pub(crate) sprite_atlas: Arc<WgpuAtlas>,
    pub(crate) event_loop_proxy: EventLoopProxy<CrossEvent>,
    pub(crate) state: CrossWindowState,
    /// Threaded compositor: the next draw bypasses cached views, as the
    /// inline driver's `needs_full_redraw` makes it after a resize. Cleared
    /// when a frame is submitted.
    pub(crate) force_next_draw: Cell<bool>,
}

impl Drop for CrossWindowInner {
    fn drop(&mut self) {
        // The swapchain goes before the window it belongs to.
        self.compositor.remove(self.compositor_key);
    }
}

/// Tracks the IME preedit lifecycle until its commit arrives.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImeCompositionState {
    #[default]
    Idle,
    Composing,
    ClearedForCommit,
}

#[derive(Default)]
pub(crate) struct CrossWindowState {
    pub(crate) callbacks: Callbacks,
    pub(crate) input_handler: RefCell<Option<PlatformInputHandler>>,
    pub(crate) mouse_position: Cell<Point<Pixels>>,
    pub(crate) modifiers: Cell<Modifiers>,
    pub(crate) capslock: Cell<Capslock>,
    pub(crate) is_hovered: Cell<bool>,
    pub(crate) resize_detector: ResizeDetector,
    pub(crate) app_id: RefCell<Option<String>>,
    /// Last time `about_to_wait` asked this window to redraw; `None` means
    /// never. It bounds how often a window that keeps wanting frames is asked.
    pub(crate) last_redraw_requested_at: Cell<Option<crate::time_ext::Instant>>,
    /// The window's background appearance lets the desktop show through.
    /// Kept for renderers made later (a lost device or swapchain).
    #[cfg(target_os = "windows")]
    pub(crate) transparent: Cell<bool>,
    /// IME state is tracked as a composition lifecycle, not inferred from
    /// nearby keyboard events or an event-count window.
    pub(crate) ime_composition: Cell<ImeCompositionState>,
    /// What winit was last told, so a frame does not tell it again.
    ime_allowed: Cell<bool>,
}

#[derive(Default)]
pub(crate) struct Callbacks {
    pub(crate) on_accessibility_request:
        Cell<Option<Box<dyn FnMut(crate::accessibility::AccessibilityRequest)>>>,
    pub(crate) on_request_frame: Cell<Option<Box<dyn FnMut(crate::RequestFrameOptions)>>>,
    pub(crate) on_frame_wanted: Cell<Option<Box<dyn FnMut() -> bool>>>,
    pub(crate) on_watch_for_changes:
        Cell<Option<Box<dyn FnMut(bool) -> Option<std::time::Duration>>>>,
    pub(crate) on_input:
        Cell<Option<Box<dyn FnMut(crate::PlatformInput) -> crate::DispatchEventResult>>>,
    pub(crate) on_active_status_change: Cell<Option<Box<dyn FnMut(bool)>>>,
    pub(crate) on_hover_status_change: Cell<Option<Box<dyn FnMut(bool)>>>,
    pub(crate) on_resize: Cell<Option<Box<dyn FnMut(crate::Size<crate::Pixels>, f32)>>>,
    pub(crate) on_moved: Cell<Option<Box<dyn FnMut()>>>,
    pub(crate) on_should_close: Cell<Option<Box<dyn FnMut() -> bool>>>,
    pub(crate) on_hit_test_window_control:
        Cell<Option<Box<dyn FnMut() -> Option<crate::WindowControlArea>>>>,
    pub(crate) on_close: Cell<Option<Box<dyn FnOnce()>>>,
    pub(crate) on_appearance_changed: Cell<Option<Box<dyn FnMut()>>>,
}

impl Callbacks {
    pub(crate) fn invoke_mut<F: ?Sized>(
        &self,
        cell: &Cell<Option<Box<F>>>,
        f: impl FnOnce(&mut F),
    ) {
        if let Some(mut cb) = cell.take() {
            f(&mut cb);
            cell.set(Some(cb));
        }
    }
}

impl CrossWindow {
    pub(crate) fn new(
        wgpu_context: Arc<WgpuContext>,
        event_loop_proxy: EventLoopProxy<CrossEvent>,
        compositor: Compositor,
    ) -> Self {
        let compositor_key = compositor.new_key();
        Self(Arc::new(CrossWindowInner {
            #[cfg(target_os = "windows")]
            touchpad: RefCell::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            accessibility: RefCell::default(),
            winit_window: OnceCell::new(),
            wgpu_context: RefCell::new(wgpu_context.clone()),
            compositor,
            compositor_key,
            sprite_atlas: Arc::new(WgpuAtlas::new(wgpu_context)),
            event_loop_proxy,
            state: CrossWindowState::default(),
            force_next_draw: Cell::new(false),
        }))
    }

    /// Draw this window with `context` instead, before it has a renderer.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn use_context(&self, context: Arc<WgpuContext>) {
        *self.0.wgpu_context.borrow_mut() = context.clone();
        self.0.sprite_atlas.reset(context);
    }

    #[cfg(target_os = "macos")]
    fn perform_macos_titlebar_double_click(window: &winit::window::Window) {
        use objc2::{
            msg_send,
            runtime::{AnyObject, NSObjectProtocol},
            sel,
        };
        use objc2_app_kit::{NSView, NSWindowStyleMask};
        use objc2_foundation::{NSGlobalDomain, NSString, NSUserDefaults, ns_string};
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use winit::platform::macos::WindowExtMacOS;

        if window.fullscreen().is_some() || window.simple_fullscreen() {
            return;
        }
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return;
        };
        // SAFETY: winit owns the view while the handle is borrowed and exposes its
        // AppKit handle only on the main thread.
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        let Some(window) = view.window() else {
            return;
        };
        let style = window.styleMask();
        if !window.isVisible() || style.contains(NSWindowStyleMask::FullScreen) {
            return;
        }

        // Read the system-wide setting without an application-domain override.
        // SAFETY: NSGlobalDomain and the key are valid Foundation strings.
        let action = unsafe {
            NSUserDefaults::standardUserDefaults()
                .persistentDomainForName(NSGlobalDomain)
                .and_then(|domain| domain.objectForKey(ns_string!("AppleActionOnDoubleClick")))
        };
        let is_action =
            |name: &NSString| action.as_deref().is_some_and(|action| name.isEqual(action));
        if is_action(ns_string!("None")) {
            return;
        }
        if is_action(ns_string!("Minimize")) {
            if style.contains(NSWindowStyleMask::Miniaturizable) {
                window.miniaturize(None);
            }
            return;
        }
        if !style.contains(NSWindowStyleMask::Resizable) {
            return;
        }

        if is_action(ns_string!("Fill")) && window.respondsToSelector(sel!(_zoomFill:)) {
            // SAFETY: AppKit implements this action on supported versions and accepts a nil sender.
            // Its Fill action honors the system's tiled-window margins.
            let _: () = unsafe { msg_send![&*window, _zoomFill: None::<&AnyObject>] };
        } else {
            // "Maximize" and the default use AppKit's zoom/restore behavior.
            window.zoom(None);
        }
    }

    #[cfg(target_os = "macos")]
    fn defer_window_action(&self, action: fn(&winit::window::Window)) {
        // AppKit runs zoom synchronously. The foreground executor drains inside
        // winit's event handler, where nested resize events queue and redraws
        // are skipped. Return to the main queue before starting the animation.
        let window = Arc::downgrade(self.window());
        dispatch2::DispatchQueue::main().exec_async(move || {
            if let Some(window) = window.upgrade() {
                action(&window);
            }
        });
    }

    /// A renderer for this window on `context`. With the threaded compositor
    /// its swapchain is configured on the compositor thread.
    pub(crate) fn make_renderer(
        &self,
        context: Arc<WgpuContext>,
        width: u32,
        height: u32,
    ) -> anyhow::Result<WgpuRenderer> {
        let window = self.window().clone();
        let atlas = self.0.sprite_atlas.clone();
        if self.0.compositor.is_threaded() {
            WgpuRenderer::new_unconfigured(context, window, atlas, width, height)
        } else {
            WgpuRenderer::new(context, window, atlas, width, height)
        }
    }

    /// Whether the next draw must bypass cached views: the renderer's last
    /// frame did not complete or its swapchain changed.
    pub(crate) fn force_render(&self) -> bool {
        self.0.force_next_draw.get()
            || self.0.compositor.needs_full_redraw(self.0.compositor_key)
    }

    /// Whether a frame would do anything: the window asked for one, or the
    /// renderer could not finish the last. Never for a window with no area,
    /// whose redraws are dropped; it is redrawn when it gets its size back.
    pub(crate) fn wants_frame(&self) -> bool {
        if !self.has_area() {
            return false;
        }
        let mut wanted = self.force_render();
        self.0
            .state
            .callbacks
            .invoke_mut(&self.0.state.callbacks.on_frame_wanted, |callback| {
                wanted |= callback();
            });
        wanted
    }

    /// Let the window look for changes, given whether the event loop `ran`
    /// anything since the last call; returns how soon it wants to look again.
    pub(crate) fn watch_for_changes(&self, ran: bool) -> Option<std::time::Duration> {
        if !self.has_area() {
            return None;
        }
        let mut again = None;
        self.0
            .state
            .callbacks
            .invoke_mut(&self.0.state.callbacks.on_watch_for_changes, |callback| {
                again = callback(ran);
            });
        again
    }

    fn has_area(&self) -> bool {
        let size = self.window().inner_size();
        size.width > 0 && size.height > 0
    }

    pub(crate) fn set_ime_allowed(&self, allowed: bool) {
        if self.0.state.ime_allowed.replace(allowed) != allowed {
            self.window().set_ime_allowed(allowed);
        }
    }

    /// Whether the window may build a frame now (credit pacing).
    pub(crate) fn frame_credit(&self) -> bool {
        self.0.compositor.frame_credit(self.0.compositor_key)
    }

    pub(crate) fn occluded_until(&self) -> Option<crate::time_ext::Instant> {
        self.with_compositor(|target| target.renderer().occluded_until())
            .flatten()
    }

    pub(crate) fn surface_revealed(&self) {
        if self
            .with_compositor(|target| target.renderer_mut().surface_revealed())
            .unwrap_or(false)
        {
            self.window().request_redraw();
        }
    }

    /// Draw and present a frame now, if the window has anything to draw.
    pub(crate) fn request_frame(&self, resizing: bool) {
        // `force_render` means "the cached-view fast paths cannot be trusted
        // this frame": the renderer's last frame did not complete (no
        // swapchain image) or the swapchain was resized. A new surface frame
        // alone never forces a render: `refresh_buffers` turns it into a
        // display-only re-present.
        let force_render = self.force_render();
        // A resize step posts its frame even over one not taken yet.
        let frame_credit =
            (resizing && self.0.compositor.is_threaded()) || self.frame_credit();

        wgpui_scope!("Main: on_request_frame callback");
        self.0
            .state
            .callbacks
            .invoke_mut(&self.0.state.callbacks.on_request_frame, |cb| {
                cb(crate::RequestFrameOptions {
                    force_render,
                    frame_credit,
                });
            });
    }

    /// The window's client area changed to `size` (physical, non-zero).
    pub(crate) fn resized(&self, size: winit::dpi::PhysicalSize<u32>) {
        let key = self.0.compositor_key;
        if self.0.compositor.resize(key, (size.width, size.height)) {
            if self.0.compositor.is_threaded() {
                self.0.force_next_draw.set(true);
            }
            return;
        }
        // No renderer yet (a 0x0 canvas at start on the web, or one dropped
        // by the compositor): make it now.
        let context = self.0.wgpu_context.borrow().clone();
        match self.make_renderer(context, size.width, size.height) {
            Ok(renderer) => {
                self.set_renderer(renderer);
                self.0.force_next_draw.set(self.0.compositor.is_threaded());
            }
            Err(error) => log::error!("Failed to create renderer from resize: {error:#}"),
        }
    }

    /// The compositor dropped this window's renderer (its swapchain was lost,
    /// or a compositor panic under `WGPUI_COMPOSITOR_PANIC=rebuild`): make a
    /// new one and draw everything again.
    pub(crate) fn rebuild_renderer(&self) {
        let context = self.0.wgpu_context.borrow().clone();
        let size = self.window().inner_size();
        if size.width > 0 && size.height > 0 {
            match self.make_renderer(context, size.width, size.height) {
                Ok(renderer) => self.set_renderer(renderer),
                Err(error) => {
                    log::error!("No renderer for the window yet: {error:#}");
                    return;
                }
            }
        }
        self.0.force_next_draw.set(true);
        self.refresh_all_views(size);
    }

    /// Refresh every view, through the resize callback.
    fn refresh_all_views(&self, size: winit::dpi::PhysicalSize<u32>) {
        let scale_factor = self.window().scale_factor() as f32;
        let logical = crate::Size {
            width: crate::Pixels(size.width as f32 / scale_factor),
            height: crate::Pixels(size.height as f32 / scale_factor),
        };
        self.0
            .state
            .callbacks
            .invoke_mut(&self.0.state.callbacks.on_resize, |callback| {
                callback(logical, scale_factor)
            });
        self.window().request_redraw();
    }

    /// Read the precision touchpad through DirectManipulation. Without it the
    /// touchpad still scrolls, through Windows' emulated wheel messages.
    #[cfg(target_os = "windows")]
    fn start_touchpad(&self) {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        if std::env::var("WGPUI_DIRECT_MANIPULATION").is_ok_and(|value| value == "0") {
            return;
        }
        let Ok(RawWindowHandle::Win32(handle)) =
            self.window().window_handle().map(|handle| handle.as_raw())
        else {
            return;
        };
        let hwnd = windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut _);
        match super::windows_touchpad::Touchpad::new(hwnd) {
            Ok(touchpad) => *self.0.touchpad.borrow_mut() = Some(touchpad),
            Err(error) => log::warn!("No DirectManipulation touchpad scrolling: {error}"),
        }
    }

    /// Whether a touchpad gesture or its coast is running, and so
    /// [`Self::dispatch_touchpad`] has to be called at the frame rate.
    #[cfg(target_os = "windows")]
    pub(crate) fn touchpad_active(&self) -> bool {
        let touchpad = self.0.touchpad.borrow();
        touchpad.as_ref().is_some_and(|touchpad| touchpad.is_active())
    }

    /// Deliver what the touchpad did since the last call, as scroll events.
    #[cfg(target_os = "windows")]
    pub(crate) fn dispatch_touchpad(&self, modifiers: Modifiers) {
        use super::windows_touchpad::TouchpadStep;

        // Taken first: handling an event may come back to this window.
        let steps = match self.0.touchpad.borrow().as_ref() {
            Some(touchpad) => touchpad.poll(),
            None => return,
        };
        let scale = self.window().scale_factor() as f32;
        for step in steps {
            let (delta, modifiers, touch_phase) = match step {
                TouchpadStep::Scroll { x, y, phase } => (
                    crate::ScrollDelta::Pixels(crate::point(
                        Pixels(x / scale),
                        Pixels(y / scale),
                    )),
                    modifiers,
                    phase,
                ),
                TouchpadStep::Zoom { lines } => (
                    crate::ScrollDelta::Lines(crate::point(0.0, lines)),
                    Modifiers {
                        control: true,
                        ..modifiers
                    },
                    crate::TouchPhase::Moved,
                ),
            };
            let event = crate::PlatformInput::ScrollWheel(crate::ScrollWheelEvent {
                position: self.0.state.mouse_position.get(),
                delta,
                modifiers,
                touch_phase,
            });
            self.0
                .state
                .callbacks
                .invoke_mut(&self.0.state.callbacks.on_input, |callback| {
                    callback(event.clone());
                });
            self.window().request_redraw();
        }
    }

    pub(crate) fn initialize(&self, winit_window: winit::window::Window) -> anyhow::Result<()> {
        let initial_size = winit_window.inner_size();

        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::{CornerPreference, WindowExtWindows};
            winit_window.set_corner_preference(CornerPreference::Round);
        }

        self.0
            .winit_window
            .set(Arc::new(winit_window))
            .expect("winit_window already initialized");

        #[cfg(target_os = "windows")]
        self.start_touchpad();

        // On WASM, winit creates the canvas but doesn't append it to the DOM.
        // We must do that ourselves.
        #[cfg(target_family = "wasm")]
        {
            use winit::platform::web::WindowExtWebSys;
            if let Some(canvas) = self.window().canvas() {
                let canvas_node: &web_sys::Node = canvas.as_ref();
                if let Some(body) = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.body())
                {
                    let _ = body.append_child(canvas_node);
                }
            }
        }

        if initial_size.width > 0 && initial_size.height > 0 {
            let context = self.0.wgpu_context.borrow().clone();
            // A busy GPU is not an error here: the renderer comes back with
            // its swapchain still to be configured and retries it.
            match self.make_renderer(context.clone(), initial_size.width, initial_size.height) {
                Ok(renderer) => {
                    self.set_renderer(renderer);
                    self.window().request_redraw();
                }
                // Recovery rebuilds every window on the new device.
                Err(error) if context.is_lost() => {
                    log::error!("No renderer on the lost GPU device: {error:#}")
                }
                Err(error) => return Err(error.context("no renderer for the window")),
            }
        }
        Ok(())
    }

    /// Give the window's compositor target `renderer` (and its swapchain),
    /// dropping any it had first.
    pub(crate) fn set_renderer(&self, renderer: WgpuRenderer) {
        self.0.compositor.set_renderer(self.0.compositor_key, renderer);
        #[cfg(target_os = "windows")]
        if self.0.state.transparent.get() {
            self.0.compositor.set_transparent(self.0.compositor_key, true);
        }
    }

    /// Run `f` on this window's compositor target; `None` while it has none.
    pub(crate) fn with_compositor<R>(
        &self,
        f: impl FnOnce(&mut CompositorTarget) -> R,
    ) -> Option<R> {
        self.0.compositor.with_target(self.0.compositor_key, f)
    }

    /// Move this window onto `context`'s device after the old one was lost:
    /// a new swapchain and renderer, an empty atlas, and a full redraw, since
    /// retained layers and cached views name atlas pages of the lost device.
    /// If no renderer can be made yet, the next resize makes one.
    pub(crate) fn rebuild_on(&self, context: Arc<WgpuContext>) {
        // The old swapchain goes first: a window holds one at a time.
        self.0.compositor.remove(self.0.compositor_key);
        *self.0.wgpu_context.borrow_mut() = context.clone();
        self.0.sprite_atlas.reset(context.clone());

        let size = self.window().inner_size();
        if size.width > 0 && size.height > 0 {
            match self.make_renderer(context, size.width, size.height) {
                Ok(renderer) => self.set_renderer(renderer),
                Err(error) => log::error!("No renderer on the new GPU device yet: {error:#}"),
            }
        }
        if self.0.compositor.is_threaded() {
            self.0.force_next_draw.set(true);
        }

        // Through the resize callback, which refreshes every view.
        self.refresh_all_views(size);
    }

    pub(crate) fn window(&self) -> &Arc<winit::window::Window> {
        self
            .0
            .winit_window
            .get()
            .expect("winit_window should be initialized")
    }

    pub(crate) fn external_drag_position(&self) -> Point<Pixels> {
        #[cfg(target_os = "windows")]
        {
            use device_query::{DeviceQuery, DeviceState};

            // winit's OLE drop target discards DragOver's coordinates, and Windows
            // does not send CursorMoved during an external drag.
            match self.window().inner_position() {
                Ok(origin) => {
                    let (x, y) = DeviceState::new().get_mouse().coords;
                    let scale_factor = self.scale_factor();
                    self.0.state.mouse_position.set(crate::point(
                        Pixels((x as f64 - origin.x as f64) as f32 / scale_factor),
                        Pixels((y as f64 - origin.y as f64) as f32 / scale_factor),
                    ));
                }
                Err(error) => log::warn!("Failed to locate file-drop window: {error}"),
            }
        }
        self.0.state.mouse_position.get()
    }

    /// Sends a `CloseWindow` event so the platform's `AppState.windows` map drops
    /// its reference and the OS window is actually destroyed.
    pub(crate) fn close_programmatically(&self) {
        if let Some(w) = self.0.winit_window.get() {
            let _ = self
                .0
                .event_loop_proxy
                .send_event(CrossEvent::CloseWindow(w.id()));
        }
    }
}

impl PlatformWindow for CrossWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        let scale_factor = self.window().scale_factor() as f32;
        let physical_size = self.window().inner_size();
        let origin = self
            .window()
            .outer_position()
            .map(|pos| Point {
                x: Pixels(pos.x as f32 / scale_factor),
                y: Pixels(pos.y as f32 / scale_factor),
            })
            .unwrap_or_default();

        Bounds {
            origin,
            size: Size {
                width: Pixels(physical_size.width as f32 / scale_factor),
                height: Pixels(physical_size.height as f32 / scale_factor),
            },
        }
    }

    fn is_maximized(&self) -> bool {
        self.window().is_maximized()
    }

    fn window_bounds(&self) -> crate::WindowBounds {
        let bounds = self.bounds();

        if let Some(_fullscreen) = self.window().fullscreen() {
            return WindowBounds::Fullscreen(bounds);
        }

        if self.window().is_maximized() {
            return WindowBounds::Maximized(bounds);
        }

        WindowBounds::Windowed(bounds)
    }

    fn content_size(&self) -> crate::Size<crate::Pixels> {
        let scale_factor = self.window().scale_factor() as f32;
        let physical_size = self.window().inner_size();

        crate::Size {
            width: Pixels(physical_size.width as f32 / scale_factor),
            height: Pixels(physical_size.height as f32 / scale_factor),
        }
    }

    fn resize(&mut self, size: crate::Size<crate::Pixels>) {
        let _ =
            self.window()
                .request_inner_size(winit::dpi::Size::Logical(winit::dpi::LogicalSize {
                    width: size.width.0 as f64,
                    height: size.height.0 as f64,
                }));
    }

    fn scale_factor(&self) -> f32 {
        self.window().scale_factor() as f32
    }

    fn appearance(&self) -> crate::WindowAppearance {
        match self.window().theme() {
            Some(winit::window::Theme::Light) => WindowAppearance::Light,
            Some(winit::window::Theme::Dark) => WindowAppearance::Dark,
            // Fallback to Light as the most common appearance across platforms.
            None => WindowAppearance::Light,
        }
    }

    fn display(&self) -> Option<std::rc::Rc<dyn crate::PlatformDisplay>> {
        let monitor = self.window().current_monitor()?;
        Some(std::rc::Rc::new(CrossDisplay::from_monitor(&monitor)))
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.0.state.mouse_position.get()
    }

    fn modifiers(&self) -> Modifiers {
        self.0.state.modifiers.get()
    }

    fn capslock(&self) -> Capslock {
        self.0.state.capslock.get()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.0
            .state
            .input_handler
            .borrow_mut()
            .replace(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.state.input_handler.borrow_mut().take()
    }

    fn prompt(
        &self,
        _level: crate::PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[crate::PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self) {
        if super::platform::quiet_windows() {
            return;
        }
        self.window().focus_window();
    }

    fn is_active(&self) -> bool {
        self.window().has_focus()
    }

    fn is_minimized(&self) -> bool {
        self.window().is_minimized().unwrap_or(false)
    }

    fn is_hovered(&self) -> bool {
        self.0.state.is_hovered.get()
    }

    fn is_resizing(&self) -> bool {
        let detector = &self.0.state.resize_detector;
        #[cfg(target_os = "macos")]
        {
            detector.is_resizing_with(|| {
                super::resize_detector::in_live_resize(self.window()).unwrap_or(false)
            })
        }
        #[cfg(not(target_os = "macos"))]
        detector.is_resizing()
    }

    fn set_title(&mut self, title: &str) {
        self.window().set_title(title);
    }

    fn set_app_id(&mut self, app_id: &str) {
        self.0.state.app_id.borrow_mut().replace(app_id.to_owned());

        // winit 0.30 has no post-creation app-id setter, so the app id must be
        // applied at window creation (see `CrossPlatform::open_window`). The two
        // Linux backends differ at runtime:
        // - X11: WM_CLASS can be updated on a live window via XChangeProperty.
        // - Wayland: the app id is fixed by the compositor at first commit and
        //   cannot be changed afterwards through winit.
        #[cfg(target_os = "linux")]
        {
            use raw_window_handle::{
                HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
            };
            use x11_dl::xlib::{PropModeReplace, Xlib};

            let (Ok(display_handle), Ok(window_handle)) = (
                self.window().display_handle(),
                self.window().window_handle(),
            ) else {
                return;
            };
            let (RawDisplayHandle::Xlib(display), RawWindowHandle::Xlib(window)) = (
                display_handle.as_raw(),
                window_handle.as_raw(),
            ) else {
                log::warn!(
                    "set_app_id on Wayland must be set at window creation; ignoring runtime change"
                );
                return;
            };

            let xlib = match Xlib::open() {
                Ok(xlib) => xlib,
                Err(error) => {
                    log::warn!("failed to load libX11 for set_app_id: {error}");
                    return;
                }
            };

            // SAFETY: the display and window pointers come from winit's raw
            // window/display handles and stay valid for the lifetime of the
            // window, which `self` holds while this runs.
            unsafe {
                let Some(display) = display.display else {
                    return;
                };
                let display = display.as_ptr().cast::<x11_dl::xlib::Display>();
                let wm_class_atom = (xlib.XInternAtom)(display, b"WM_CLASS\0".as_ptr().cast(), 0);
                let string_atom = (xlib.XInternAtom)(display, b"STRING\0".as_ptr().cast(), 0);
                let class = format!("{app_id}\0{app_id}\0");
                (xlib.XChangeProperty)(
                    display,
                    window.window,
                    wm_class_atom,
                    string_atom,
                    8,
                    PropModeReplace,
                    class.as_ptr(),
                    class.len() as i32,
                );
                (xlib.XFlush)(display);
            }
        }
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        #[cfg(target_os = "windows")]
        {
            let transparent = background_appearance != WindowBackgroundAppearance::Opaque;
            if self.0.state.transparent.replace(transparent) != transparent {
                self.0
                    .compositor
                    .set_transparent(self.0.compositor_key, transparent);
                self.0.force_next_draw.set(true);
                self.window().request_redraw();
            }
        }

        let window = self.window();

        match background_appearance {
            WindowBackgroundAppearance::Opaque => {
                window.set_transparent(false);
                window.set_blur(false);
                #[cfg(target_os = "windows")]
                window.set_system_backdrop(BackdropType::None);
            }
            WindowBackgroundAppearance::Transparent => {
                window.set_transparent(true);
                window.set_blur(false);
                #[cfg(target_os = "windows")]
                window.set_system_backdrop(BackdropType::None);
            }
            WindowBackgroundAppearance::Blurred => {
                window.set_transparent(true);
                window.set_blur(true);
                #[cfg(target_os = "windows")]
                window.set_system_backdrop(BackdropType::TransientWindow);
            }
            WindowBackgroundAppearance::MicaBackdrop => {
                window.set_transparent(true);
                window.set_blur(false);
                #[cfg(target_os = "windows")]
                window.set_system_backdrop(BackdropType::MainWindow);
            }
            WindowBackgroundAppearance::MicaAltBackdrop => {
                window.set_transparent(true);
                window.set_blur(false);
                #[cfg(target_os = "windows")]
                window.set_system_backdrop(BackdropType::TabbedWindow);
            }
        }
    }

    fn minimize(&self) {
        self.window().set_minimized(true);
    }

    fn zoom(&self) {
        if super::platform::quiet_windows() {
            return;
        }
        #[cfg(target_os = "macos")]
        self.defer_window_action(|window| window.set_maximized(!window.is_maximized()));
        #[cfg(not(target_os = "macos"))]
        self.window().set_maximized(!self.window().is_maximized());
    }

    #[cfg(target_os = "macos")]
    fn titlebar_double_click(&self) {
        use winit::platform::macos::WindowExtMacOS;

        if super::platform::quiet_windows()
            || self.is_fullscreen()
            || self.window().simple_fullscreen()
        {
            return;
        }

        self.defer_window_action(Self::perform_macos_titlebar_double_click);
    }

    fn toggle_fullscreen(&self) {
        self.window()
            .set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
    }

    fn is_fullscreen(&self) -> bool {
        self.window().fullscreen().is_some()
    }

    fn on_accessibility_request(
        &self,
        callback: Box<dyn FnMut(crate::accessibility::AccessibilityRequest)>,
    ) {
        self.0
            .state
            .callbacks
            .on_accessibility_request
            .set(Some(callback));
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn update_accessibility(&self, tree: &mut dyn FnMut() -> native_accesskit::TreeUpdate) {
        if let Some(adapter) = self.0.accessibility.borrow_mut().as_mut() {
            adapter.update_if_active(tree);
        }
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(crate::RequestFrameOptions)>) {
        self.0.state.callbacks.on_request_frame.set(Some(callback));
    }

    fn on_frame_wanted(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.state.callbacks.on_frame_wanted.set(Some(callback));
    }

    fn on_watch_for_changes(
        &self,
        callback: Box<dyn FnMut(bool) -> Option<std::time::Duration>>,
    ) {
        self.0
            .state
            .callbacks
            .on_watch_for_changes
            .set(Some(callback));
    }

    fn on_input(
        &self,
        callback: Box<dyn FnMut(crate::PlatformInput) -> crate::DispatchEventResult>,
    ) {
        self.0.state.callbacks.on_input.set(Some(callback));
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0
            .state
            .callbacks
            .on_active_status_change
            .set(Some(callback));
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0
            .state
            .callbacks
            .on_hover_status_change
            .set(Some(callback));
    }

    fn on_resize(&self, callback: Box<dyn FnMut(crate::Size<crate::Pixels>, f32)>) {
        self.0.state.callbacks.on_resize.set(Some(callback));
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.0.state.callbacks.on_moved.set(Some(callback));
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.state.callbacks.on_should_close.set(Some(callback));
    }

    fn on_hit_test_window_control(
        &self,
        callback: Box<dyn FnMut() -> Option<crate::WindowControlArea>>,
    ) {
        self.0
            .state
            .callbacks
            .on_hit_test_window_control
            .set(Some(callback));
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.state.callbacks.on_close.set(Some(callback));
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.0
            .state
            .callbacks
            .on_appearance_changed
            .set(Some(callback));
    }

    fn submit_frame(&self, packet: crate::frame_packet::FramePacket) {
        self.0.force_next_draw.set(false);
        let feedback_waiting = self.0.compositor.submit(self.0.compositor_key, packet);
        // Whatever the renderer skipped this frame is only restored by a
        // draw that answers its re-record requests. Without scheduling one,
        // a window with nothing else going on showed a blank panel until
        // an unrelated redraw (the viewport's periodic full render, 2.5 s).
        // (The threaded compositor wakes the window itself.)
        if feedback_waiting {
            self.window().request_redraw();
        }
    }

    fn frame_credit(&self) -> bool {
        CrossWindow::frame_credit(self)
    }

    fn composite_surface_frames(&self) -> bool {
        self.0.compositor.surface_frame(self.0.compositor_key)
    }

    fn snapshot_frame(&self, scene: &crate::Scene) -> Option<crate::platform::FrameSnapshot> {
        fn snapshot(
            renderer: &WgpuRenderer,
            scene: &crate::Scene,
        ) -> crate::platform::FrameSnapshot {
            let (width, height) = renderer.frame_size();
            crate::platform::FrameSnapshot {
                width,
                height,
                presented: renderer.read_back_presented(),
                fresh: renderer.render_scene_fresh(scene),
                renderer_report: renderer.describe_scene_state(scene),
            }
        }
        if !self.0.compositor.is_threaded() {
            return self.with_compositor(|target| snapshot(target.renderer(), scene));
        }
        // The threaded compositor answers for the scene it drew last, which
        // is the window's rendered scene once its packet was taken.
        self.0
            .compositor
            .query(
                self.0.compositor_key,
                super::compositor_thread::QUERY_WAIT * 8,
                |target| {
                    let scene = target.last()?.scene.clone();
                    Some(snapshot(target.renderer(), &scene))
                },
            )
            .flatten()
    }

    fn take_renderer_requests(&mut self) -> crate::frame_packet::RendererRequests {
        self.0.compositor.take_requests(self.0.compositor_key)
    }

    fn completed_frame(&self) {
        // Input handlers are rebuilt during painting. Synchronize IME here so
        // temporary take_input_handler() calls during key dispatch do not
        // spuriously toggle IME state.
        let ime_allowed =
            self.window().has_focus() && self.0.state.input_handler.borrow().is_some();
        self.set_ime_allowed(ime_allowed);
    }

    fn create_wgpu_surface(
        &self,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Option<WgpuSurfaceHandle> {
        self.create_wgpu_surface_with_color_conversion(
            width,
            height,
            format,
            crate::SurfaceColorConversion::None,
        )
    }

    fn create_wgpu_surface_with_color_conversion(
        &self,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        color_conversion: crate::SurfaceColorConversion,
    ) -> Option<WgpuSurfaceHandle> {
        let ctx = self.0.wgpu_context.borrow().clone();
        let registry = ctx.surface_registry.clone();
        let surface_id = registry.create_with_color_conversion(
            &ctx.device,
            width,
            height,
            format,
            color_conversion,
        );

        // Build the present trigger. Threaded compositor: wake it, and it
        // shows the new frame under the scene it holds, without the UI.
        // Inline: send a CrossEvent to wake the event loop and request a
        // redraw for this window.
        let present_trigger: Arc<dyn Fn() + Send + Sync> =
            match self.0.compositor.surface_waker(self.0.compositor_key) {
                Some(waker) => waker,
                None => {
                    let proxy = self.0.event_loop_proxy.clone();
                    let window_id = self.0.winit_window.get().map(|w| w.id());
                    Arc::new(move || {
                        if let Some(wid) = window_id {
                            let _ = proxy.send_event(CrossEvent::SurfacePresent(wid));
                        }
                    })
                }
            };

        Some(WgpuSurfaceHandle::new(
            ctx.device.clone(),
            ctx.queue.clone(),
            surface_id,
            registry,
            present_trigger,
            ctx.gpu_submit_lock.clone(),
            ctx.device_lost.clone(),
            width,
            height,
            format,
            color_conversion,
        ))
    }

    fn sprite_atlas(&self) -> std::sync::Arc<dyn crate::PlatformAtlas> {
        self.0.sprite_atlas.clone()
    }

    #[cfg(feature = "flamegraph")]
    fn gpu_memory_snapshot(&self) -> Option<crate::GpuMemorySnapshot> {
        self.0.compositor.query(
            self.0.compositor_key,
            super::compositor_thread::QUERY_WAIT,
            |target| target.renderer().gpu_memory_snapshot(),
        )
    }

    #[cfg(feature = "flamegraph")]
    fn gpu_device_and_queue(&self) -> Option<(wgpu::Device, wgpu::Queue)> {
        // The renderer draws on the window's context; asked of the context,
        // so the threaded compositor need not be.
        self.0
            .compositor
            .has_target(self.0.compositor_key)
            .then(|| {
                let context = self.0.wgpu_context.borrow();
                (context.device.clone(), context.queue.clone())
            })
    }

    fn gpu_specs(&self) -> Option<crate::GpuSpecs> {
        self.0
            .compositor
            .has_target(self.0.compositor_key)
            .then(|| {
                let info = self.0.wgpu_context.borrow().adapter.get_info();
                crate::GpuSpecs {
                    is_software_emulated: info.device_type == wgpu::DeviceType::Cpu,
                    device_name: info.name,
                    driver_name: info.driver,
                    driver_info: info.driver_info,
                }
            })
    }

    fn update_ime_position(&self, bounds: crate::Bounds<crate::Pixels>) {
        let window = self.window();
        let scale_factor = window.scale_factor() as f64;
        window.set_ime_cursor_area(
            winit::dpi::PhysicalPosition::new(
                bounds.origin.x.0 as f64 * scale_factor,
                bounds.origin.y.0 as f64 * scale_factor,
            ),
            winit::dpi::PhysicalSize::new(
                (bounds.size.width.0 as f64 * scale_factor).round().max(1.0) as u32,
                (bounds.size.height.0 as f64 * scale_factor).round().max(1.0) as u32,
            ),
        );
    }

    fn start_window_move(&self) {
        let _ = self.window().drag_window();
    }

    fn set_window_position(&self, position: crate::Point<crate::Pixels>) {
        let scale = self.window().scale_factor() as f32;
        let physical = winit::dpi::PhysicalPosition::new(
            (position.x.0 * scale) as i32,
            (position.y.0 * scale) as i32,
        );
        if super::platform::quiet_windows() {
            return;
        }
        self.window().set_outer_position(physical);
    }

    fn with_winit_window(&self, f: &mut dyn FnMut(&winit::window::Window)) {
        f(self.window());
    }

    fn start_window_resize(&self, edge: ResizeEdge) {
        use winit::window::ResizeDirection;
        let direction = match edge {
            ResizeEdge::Top => ResizeDirection::North,
            ResizeEdge::TopRight => ResizeDirection::NorthEast,
            ResizeEdge::Right => ResizeDirection::East,
            ResizeEdge::BottomRight => ResizeDirection::SouthEast,
            ResizeEdge::Bottom => ResizeDirection::South,
            ResizeEdge::BottomLeft => ResizeDirection::SouthWest,
            ResizeEdge::Left => ResizeDirection::West,
            ResizeEdge::TopLeft => ResizeDirection::NorthWest,
        };
        let _ = self.window().drag_resize_window(direction);
    }

    fn window_decorations(&self) -> Decorations {
        if self.window().is_decorated() {
            Decorations::Server
        } else {
            Decorations::Client {
                tiling: crate::Tiling::default(),
            }
        }
    }

    fn close_programmatically(&self) {
        CrossWindow::close_programmatically(self);
    }
}

impl raw_window_handle::HasDisplayHandle for CrossWindow {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        self.window().display_handle()
    }
}

impl raw_window_handle::HasWindowHandle for CrossWindow {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        self.window().window_handle()
    }
}
