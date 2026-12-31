use crate::{
    BackgroundExecutor, Capslock, DummyKeyboardMapper, ExternalPaths, FileDropEvent,
    ForegroundExecutor, KeyDownEvent, KeyUpEvent, Keystroke, ModifierSides, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Platform, PlatformInput, PlatformWindow as _, PriorityQueueReceiver,
    RunnableVariant, ScrollWheelEvent, WgpuOptions,
    platform::cross::{
        compositor::Compositor,
        dispatcher::{CrossEvent, Dispatcher},
        keyboard::CrossKeyboardLayout,
        render_context::{ContextSlot, WgpuContext},
        text_system::CosmicTextSystem,
        window::{CrossWindow, ImeCompositionState},
    },
    point,
};

#[cfg(target_os = "macos")]
use winit::platform::macos::WindowAttributesExtMacOS;

/// The context to use instead of `context`, whose GPU cannot present to
/// `window`. `None` if it can, or if no GPU that can was found.
#[cfg(not(target_family = "wasm"))]
fn presentable_context(
    context: &WgpuContext,
    options: &WgpuOptions,
    window: &winit::window::Window,
) -> Option<std::sync::Arc<WgpuContext>> {
    match context.presenting_to(options, window) {
        Ok(replacement) => replacement.map(std::sync::Arc::new),
        Err(error) => {
            log::error!("No GPU can present to the window: {error:#}");
            None
        }
    }
}

fn device_button_to_gpui(button: u32) -> Option<MouseButton> {
    match button {
        0 => Some(MouseButton::Left),
        1 => Some(MouseButton::Right),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Navigate(crate::NavigationDirection::Back)),
        4 => Some(MouseButton::Navigate(crate::NavigationDirection::Forward)),
        _ => None,
    }
}
use crate::time_ext::Instant;
use anyhow::{Context as _, Result};
#[cfg(not(target_family = "wasm"))]
use arboard::Clipboard as ArboardClipboard;
#[cfg(not(target_family = "wasm"))]
use clipboard_rs::{
    Clipboard as _, ClipboardContent, ClipboardContext, ContentFormat, RustImageData,
    common::RustImage as _,
};
use collections::FxHashMap;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

#[cfg(not(target_family = "wasm"))]
use super::single_instance::SingleInstance;
use winit::event_loop::ActiveEventLoop;

/// The winit event loop and `AppState` for the callback currently running on
/// the event-loop thread. Shared between `CrossPlatform` (which needs it to
/// answer `Platform` calls made from inside callbacks) and `AppState` (which
/// sets it around each callback).
type ActiveContext = Rc<Cell<Option<(*const ActiveEventLoop, *mut AppState)>>>;

/// `PULSAR_OFFSCREEN_WINDOWS=1` opens every window far off the desktop, never activated, and
/// never focuses, raises, maximizes or moves it back, so scripted runs (MCP checks) never come
/// in front of the user. Screenshots still render.
pub(crate) fn offscreen_windows() -> bool {
    static OFFSCREEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFFSCREEN
        .get_or_init(|| std::env::var_os("PULSAR_OFFSCREEN_WINDOWS").is_some_and(|v| v == "1"))
}

/// `PULSAR_BACKGROUND_WINDOWS=1` opens every window at its normal place on the desktop but
/// behind every other window, never activated, so a scripted run never comes in front of the
/// user, who can still bring it up from the taskbar. Like [`offscreen_windows`], the app never
/// focuses, raises, maximizes or moves it itself.
pub(crate) fn background_windows() -> bool {
    static BACKGROUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BACKGROUND
        .get_or_init(|| std::env::var_os("PULSAR_BACKGROUND_WINDOWS").is_some_and(|v| v == "1"))
}

/// Either mode is on: the app must not focus, activate, raise, maximize or move windows.
pub(crate) fn quiet_windows() -> bool {
    offscreen_windows() || background_windows()
}

#[cfg(target_os = "macos")]
fn configure_live_resize_view(window: &winit::window::Window) {
    use objc2_app_kit::{NSView, NSViewLayerContentsPlacement, NSViewLayerContentsRedrawPolicy};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(RawWindowHandle::AppKit(handle)) = window.window_handle().map(|handle| handle.as_raw())
    else {
        return;
    };
    // SAFETY: winit owns this view and provides an AppKit handle only on the main thread.
    unsafe {
        let view = handle.ns_view.cast::<NSView>().as_ref();
        view.setLayerContentsPlacement(NSViewLayerContentsPlacement::TopLeft);
        view.setLayerContentsRedrawPolicy(
            NSViewLayerContentsRedrawPolicy::NSViewLayerContentsRedrawDuringViewResize,
        );
    }
}

/// Puts a window at the bottom of the Z order without activating it (Windows only).
#[cfg(target_os = "windows")]
fn send_window_to_back(window: &winit::window::Window) {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|handle| handle.as_raw())
    else {
        return;
    };
    let hwnd = windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut _);
    if let Err(error) = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    } {
        log::warn!("Could not send the window behind the others: {error}");
    }
}

#[cfg(not(target_os = "windows"))]
fn send_window_to_back(_window: &winit::window::Window) {}

/// Where [`offscreen_windows`] puts a window: left of any desktop.
pub(crate) const OFFSCREEN_X: f64 = -20000.0;

fn with_active_context<R>(
    active_context: &ActiveContext,
    f: impl FnOnce(&ActiveEventLoop, &mut AppState) -> R,
) -> Option<R> {
    let (loop_ptr, app_ptr) = active_context.get()?;
    // SAFETY: We strictly manage these pointers during winit callbacks
    unsafe { Some(f(&*loop_ptr, &mut *app_ptr)) }
}

pub(crate) struct CrossPlatform {
    background_executor: BackgroundExecutor,
    foreground_executor: ForegroundExecutor,
    text_system: Arc<CosmicTextSystem>,
    wgpu_context: ContextSlot,
    /// Why the slot was left empty at the start.
    gpu_error: Option<String>,
    wgpu_options: WgpuOptions,
    main_rx: PriorityQueueReceiver<RunnableVariant>,
    event_loop: Cell<Option<winit::event_loop::EventLoop<CrossEvent>>>,
    event_loop_proxy: winit::event_loop::EventLoopProxy<CrossEvent>,
    callbacks: Rc<PlatformCallbacks>,
    #[cfg(target_os = "macos")]
    _open_urls_handler: super::macos_open_urls::OpenUrlsHandler,
    menus: RefCell<Option<Vec<crate::OwnedMenu>>>,
    dock_menu: RefCell<Vec<crate::OwnedMenuItem>>,
    #[cfg(not(target_family = "wasm"))]
    clipboard: Option<ClipboardContext>,
    #[cfg(not(target_family = "wasm"))]
    single_instance: RefCell<Option<SingleInstance>>,
    active_context: ActiveContext,
    /// Every window's renderer and swapchain (inline driver).
    compositor: Compositor,
}

#[cfg(not(target_family = "wasm"))]
fn system_clipboard_contents(item: &crate::ClipboardItem) -> Option<Vec<ClipboardContent>> {
    let mut contents = Vec::new();
    if let Some(text) = item.text() {
        contents.push(ClipboardContent::Text(text));
    }
    for entry in item.entries() {
        match entry {
            crate::ClipboardEntry::Image(image) => match RustImageData::from_bytes(image.bytes()) {
                Ok(image) => contents.push(ClipboardContent::Image(image)),
                Err(error) => log::warn!("failed to decode clipboard image: {error}"),
            },
            crate::ClipboardEntry::Custom { format, data } => contents.push(
                ClipboardContent::Other(format.native_name().to_owned(), data.clone()),
            ),
            _ => {}
        }
    }
    (!contents.is_empty()).then_some(contents)
}

#[cfg(not(target_family = "wasm"))]
fn clipboard_item_from_contents(
    contents: Vec<ClipboardContent>,
    formats: &[crate::ClipboardFormat],
) -> Option<crate::ClipboardItem> {
    let entries = contents
        .into_iter()
        .filter_map(|content| match content {
            ClipboardContent::Text(text) => Some(crate::ClipboardEntry::String(text.into())),
            ClipboardContent::Image(image) => match image.to_png() {
                Ok(png) => Some(crate::ClipboardEntry::Image(crate::Image::from_bytes(
                    crate::ImageFormat::Png,
                    png.get_bytes().to_vec(),
                ))),
                Err(error) => {
                    log::warn!("failed to encode clipboard image: {error}");
                    None
                }
            },
            ClipboardContent::Other(name, data) => formats
                .iter()
                .find(|format| format.native_name() == name)
                .map(|format| crate::ClipboardEntry::Custom {
                    format: *format,
                    data,
                }),
            _ => None,
        })
        .collect::<Vec<_>>();
    (!entries.is_empty()).then_some(crate::ClipboardItem { entries })
}

#[derive(Default)]
struct PlatformCallbacks {
    on_open_urls: Cell<Option<Box<dyn FnMut(Vec<String>)>>>,
    #[cfg(target_os = "macos")]
    pending_open_urls: RefCell<Vec<String>>,
    on_quit: Cell<Option<Box<dyn FnMut()>>>,
    on_reopen: Cell<Option<Box<dyn FnMut()>>>,
    on_app_menu_action: Cell<Option<Box<dyn FnMut(&dyn crate::Action)>>>,
    on_will_open_app_menu: Cell<Option<Box<dyn FnMut()>>>,
    on_validate_app_menu_command: Cell<Option<Box<dyn FnMut(&dyn crate::Action) -> bool>>>,
}

/// Static span name for a window event, so the loop can attribute time per kind.
fn window_event_span_name(event: &winit::event::WindowEvent) -> &'static str {
    use winit::event::WindowEvent as E;
    match event {
        E::RedrawRequested => "Main: WindowEvent::RedrawRequested",
        E::CursorMoved { .. } => "Main: WindowEvent::CursorMoved",
        E::MouseInput { .. } => "Main: WindowEvent::MouseInput",
        E::MouseWheel { .. } => "Main: WindowEvent::MouseWheel",
        E::KeyboardInput { .. } => "Main: WindowEvent::KeyboardInput",
        E::ModifiersChanged(_) => "Main: WindowEvent::ModifiersChanged",
        E::Resized(_) => "Main: WindowEvent::Resized",
        E::Moved(_) => "Main: WindowEvent::Moved",
        E::Focused(_) => "Main: WindowEvent::Focused",
        E::CursorEntered { .. } => "Main: WindowEvent::CursorEntered",
        E::CursorLeft { .. } => "Main: WindowEvent::CursorLeft",
        E::ScaleFactorChanged { .. } => "Main: WindowEvent::ScaleFactorChanged",
        E::Ime(_) => "Main: WindowEvent::Ime",
        E::CloseRequested => "Main: WindowEvent::CloseRequested",
        _ => "Main: WindowEvent::other",
    }
}

struct AppState {
    #[cfg(target_os = "macos")]
    launched: bool,
    windows: FxHashMap<winit::window::WindowId, CrossWindow>,
    window_handles: FxHashMap<winit::window::WindowId, crate::AnyWindowHandle>,
    on_finish_launching: Cell<Option<Box<dyn 'static + FnOnce()>>>,
    callbacks: Rc<PlatformCallbacks>,
    main_rx: PriorityQueueReceiver<RunnableVariant>,
    current_modifiers: Modifiers,
    modifier_sides: ModifierSides,
    pressed_button: Option<MouseButton>,
    click_state: ClickState,
    active_window_id: Cell<Option<winit::window::WindowId>>,
    hovered_window_id: Cell<Option<winit::window::WindowId>>,
    hovered_external_paths: Vec<PathBuf>,
    active_context: ActiveContext,
    /// Open span covering the time the event loop is blocked in the OS waiting
    /// for its next event (from the end of `about_to_wait` to `new_events`).
    idle_scope: Option<Box<dyn Send>>,
    pending_releases: FxHashMap<winit::window::WindowId, HashSet<MouseButton>>,
    wgpu_context: ContextSlot,
    wgpu_options: WgpuOptions,
    /// Something ran since the last `about_to_wait`.
    ran_since_wait: bool,
    /// When a replacement for a lost device was last tried and failed.
    #[cfg(not(target_family = "wasm"))]
    last_device_attempt: Option<Instant>,
    #[cfg(target_family = "wasm")]
    proxy: winit::event_loop::EventLoopProxy<CrossEvent>,
    compositor: Compositor,
}

struct ClickState {
    last_button: MouseButton,
    last_position: crate::Point<Pixels>,
    last_time: Option<Instant>,
    current_count: usize,
}

impl CrossPlatform {
    pub fn new(wgpu_options: WgpuOptions, locale: Option<String>) -> Result<Self> {
        Self::new_impl(false, wgpu_options, locale)
    }

    pub fn new_headless(wgpu_options: WgpuOptions, locale: Option<String>) -> Result<Self> {
        Self::new_impl(true, wgpu_options, locale)
    }

    fn new_impl(headless: bool, wgpu_options: WgpuOptions, locale: Option<String>) -> Result<Self> {
        // On WASM the context needs an async init: the slot stays empty and
        // run() fills it.
        #[cfg(target_family = "wasm")]
        let (wgpu_context, gpu_error) = (ContextSlot::default(), None);
        #[cfg(not(target_family = "wasm"))]
        let (wgpu_context, gpu_error) = if headless {
            (ContextSlot::default(), None)
        } else {
            ContextSlot::open(&wgpu_options)
        };

        let (main_tx, main_rx) = PriorityQueueReceiver::new();
        #[cfg(not(target_family = "wasm"))]
        let clipboard = match ClipboardContext::new() {
            Ok(clipboard) => Some(clipboard),
            Err(error) => {
                log::warn!("failed to initialize custom-format clipboard support: {error}");
                None
            }
        };
        let mut event_loop =
            winit::event_loop::EventLoop::<CrossEvent>::with_user_event().build()?;
        event_loop.set_control_flow(winit::event_loop::ControlFlow::Poll);
        let event_loop_proxy = event_loop.create_proxy();
        #[cfg(target_os = "macos")]
        let open_urls_handler = super::macos_open_urls::OpenUrlsHandler::new(event_loop_proxy.clone())?;

        let dispatcher = Arc::new(Dispatcher::new(main_tx, event_loop_proxy.clone()));
        let background_executor = BackgroundExecutor::new(dispatcher.clone());
        let foreground_executor = ForegroundExecutor::new(dispatcher);

        let text_system = Arc::new(CosmicTextSystem::with_locale(locale));
        let compositor = if headless {
            Compositor::default()
        } else {
            Compositor::new(&event_loop_proxy)
        };

        Ok(Self {
            background_executor,
            foreground_executor,
            text_system,
            wgpu_context,
            gpu_error,
            wgpu_options,
            main_rx,
            event_loop: Cell::new(Some(event_loop)),
            event_loop_proxy,
            callbacks: Rc::new(PlatformCallbacks::default()),
            #[cfg(target_os = "macos")]
            _open_urls_handler: open_urls_handler,
            menus: RefCell::new(None),
            dock_menu: RefCell::new(Vec::new()),
            #[cfg(not(target_family = "wasm"))]
            clipboard,
            #[cfg(not(target_family = "wasm"))]
            single_instance: RefCell::new(None),
            active_context: Rc::new(Cell::new(None)),
            compositor,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn enable_single_instance(&self, app_id: &str) -> Result<()> {
        if self.single_instance.borrow().is_some() {
            return Ok(());
        }

        let proxy = self.event_loop_proxy.clone();
        let instance = SingleInstance::acquire(app_id, move || {
            if proxy
                .send_event(CrossEvent::SingleInstanceActivated)
                .is_err()
            {
                log::warn!("another instance was launched after the event loop ended");
            }
        })?;
        self.single_instance.borrow_mut().replace(instance);
        Ok(())
    }

    #[cfg(target_family = "wasm")]
    fn enable_single_instance(&self, _app_id: &str) -> Result<()> {
        Err(anyhow::anyhow!("single instance not supported on WASM"))
    }
}

impl Platform for CrossPlatform {
    fn gpu_error(&self) -> Option<String> {
        self.gpu_error.clone()
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.background_executor.clone()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.foreground_executor.clone()
    }

    fn text_system(&self) -> Arc<dyn crate::PlatformTextSystem> {
        self.text_system.clone()
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        #[cfg(target_family = "wasm")]
        web_sys::console::log_1(&"WGPUI: CrossPlatform::run entered".into());
        let mut event_loop = self.event_loop.take().expect("App is already running");

        #[cfg(target_family = "wasm")]
        let mut app_state = AppState {
            windows: Default::default(),
            window_handles: Default::default(),
            on_finish_launching: Cell::new(Some(on_finish_launching)),
            callbacks: self.callbacks.clone(),
            main_rx: self.main_rx.clone(),
            current_modifiers: Modifiers::default(),
            modifier_sides: ModifierSides::default(),
            pressed_button: None,
            click_state: ClickState {
                last_button: MouseButton::Left,
                last_position: point(Pixels(0.0), Pixels(0.0)),
                last_time: None,
                current_count: 0,
            },
            active_window_id: Cell::new(None),
            hovered_window_id: Cell::new(None),
            hovered_external_paths: Vec::new(),
            pending_releases: FxHashMap::default(),
            active_context: self.active_context.clone(),
            idle_scope: None,
            ran_since_wait: false,
            wgpu_context: self.wgpu_context.clone(),
            wgpu_options: self.wgpu_options.clone(),
            proxy: self.event_loop_proxy.clone(),
            compositor: self.compositor.clone(),
        };

        #[cfg(not(target_family = "wasm"))]
        let mut app_state = AppState {
            #[cfg(target_os = "macos")]
            launched: false,
            windows: Default::default(),
            window_handles: Default::default(),
            on_finish_launching: Cell::new(Some(on_finish_launching)),
            callbacks: self.callbacks.clone(),
            main_rx: self.main_rx.clone(),
            current_modifiers: Modifiers::default(),
            modifier_sides: ModifierSides::default(),
            pressed_button: None,
            click_state: ClickState {
                last_button: MouseButton::Left,
                last_position: point(Pixels(0.0), Pixels(0.0)),
                last_time: None,
                current_count: 0,
            },
            active_window_id: Cell::new(None),
            hovered_window_id: Cell::new(None),
            hovered_external_paths: Vec::new(),
            pending_releases: FxHashMap::default(),
            active_context: self.active_context.clone(),
            idle_scope: None,
            ran_since_wait: false,
            wgpu_context: self.wgpu_context.clone(),
            wgpu_options: self.wgpu_options.clone(),
            last_device_attempt: None,
            compositor: self.compositor.clone(),
        };

        #[cfg(target_family = "wasm")]
        {
            web_sys::console::log_1(&"WGPUI: calling run_app".into());
            let _ = event_loop.run_app(&mut app_state);
            web_sys::console::log_1(&"WGPUI: run_app returned (unexpected)".into());
        }
        #[cfg(not(target_family = "wasm"))]
        event_loop
            .run_app(&mut app_state)
            .expect("Failed to run App");
    }

    fn quit(&self) {
        // NOTE(mdeand): The event loop will exit when all windows are closed and there are no
        // NOTE(mdeand): more events to process. For an explicit quit, we rely on winit's exit
        // NOTE(mdeand): mechanism via the ActiveEventLoop.
        with_active_context(&self.active_context, |event_loop, _| {
            event_loop.exit();
        });
    }

    #[cfg(not(target_family = "wasm"))]
    fn restart(&self, binary_path: Option<std::path::PathBuf>) {
        let binary_path = match binary_path {
            Some(path) => path,
            None => match std::env::current_exe() {
                Ok(path) => path,
                Err(err) => {
                    log::error!("failed to resolve current executable for restart: {err:?}");
                    return;
                }
            },
        };

        let mut command = std::process::Command::new(&binary_path);
        command.args(std::env::args_os().skip(1));
        #[expect(
            clippy::disallowed_methods,
            reason = "nothing is left to block: the app quits right after"
        )]
        let spawned = command.spawn();
        if let Err(err) = spawned {
            log::error!("failed to restart app with executable {binary_path:?}: {err:?}");
            return;
        }

        self.quit();
    }

    #[cfg(target_family = "wasm")]
    fn restart(&self, _binary_path: Option<std::path::PathBuf>) {
        log::warn!("restart is not supported on WASM");
    }

    fn activate(&self, ignoring_other_apps: bool) {
        if quiet_windows() {
            return;
        }
        activate_native_app(ignoring_other_apps);
        with_active_context(&self.active_context, |_, app_state| {
            for window in app_state.windows.values() {
                window.window().set_visible(true);
            }

            if let Some(active_window_id) = app_state.active_window_id.get()
                && let Some(window) = app_state.windows.get(&active_window_id)
            {
                window.window().focus_window();
                return;
            }

            if let Some(window) = app_state.windows.values().next() {
                window.window().focus_window();
            }
        });
    }

    fn hide(&self) {
        hide_native_app();
        with_active_context(&self.active_context, |_, app_state| {
            for window in app_state.windows.values() {
                window.window().set_visible(false);
            }
        });
    }

    fn hide_other_apps(&self) {
        hide_other_native_apps();
    }

    fn unhide_other_apps(&self) {
        unhide_other_native_apps();
    }

    fn displays(&self) -> Vec<Rc<dyn crate::PlatformDisplay>> {
        with_active_context(&self.active_context, |event_loop, _| {
            collect_displays(event_loop).0
        })
        .unwrap_or_default()
    }

    fn primary_display(&self) -> Option<Rc<dyn crate::PlatformDisplay>> {
        with_active_context(&self.active_context, |event_loop, _| {
            let (displays, primary_id) = collect_displays(event_loop);
            primary_id.and_then(|primary_id| {
                displays
                    .into_iter()
                    .find(|display| display.id() == primary_id)
            })
        })
        .flatten()
    }

    fn active_window(&self) -> Option<crate::AnyWindowHandle> {
        with_active_context(&self.active_context, |_, app_state| {
            app_state
                .active_window_id
                .get()
                .and_then(|window_id| app_state.window_handles.get(&window_id).copied())
        })
        .flatten()
    }

    fn open_window(
        &self,
        handle: crate::AnyWindowHandle,
        options: crate::WindowParams,
    ) -> anyhow::Result<Box<dyn crate::PlatformWindow>> {
        let window = CrossWindow::new(
            self.wgpu_context
                .get()
                .context("no graphics device to draw a window with")?,
            self.event_loop_proxy.clone(),
            self.compositor.clone(),
        );

        with_active_context(&self.active_context, |event_loop, app_state| -> Result<()> {
            let bounds = options.bounds;
            let use_client_decorations = matches!(
                options.window_decorations,
                Some(crate::WindowDecorations::Client)
            );
            let mut window_origin = bounds.origin;
            if let Some(display_id) = options.display_id {
                if let Some(display) = collect_displays(event_loop)
                    .0
                    .into_iter()
                    .find(|display| display.id() == display_id)
                {
                    window_origin = display.default_bounds().origin;
                }
            }
            let mut attributes = winit::window::Window::default_attributes()
                .with_title(
                    options
                        .titlebar
                        .as_ref()
                        .and_then(|t| t.title.as_ref())
                        .map(|t| t.to_string())
                        .unwrap_or_else(|| "GPUI".into()),
                )
                .with_decorations(!use_client_decorations)
                .with_resizable(options.is_resizable)
                .with_visible(
                    !cfg!(any(target_os = "macos", target_os = "linux", target_os = "windows"))
                        && options.show,
                )
                .with_position(winit::dpi::LogicalPosition::new(
                    window_origin.x.0 as f64,
                    window_origin.y.0 as f64,
                ))
                .with_inner_size(winit::dpi::LogicalSize::new(
                    bounds.size.width.0 as f64,
                    bounds.size.height.0 as f64,
                ));

            if let Some(min_size) = options.window_min_size {
                attributes = attributes.with_min_inner_size(winit::dpi::LogicalSize::new(
                    min_size.width.0 as f64,
                    min_size.height.0 as f64,
                ));
            }

            // Set the window/application icon when one is provided.
            // On Windows this controls the titlebar + taskbar icon.
            // On macOS, winit only sets the minimised-window thumbnail;
            // we explicitly call `NSApp setApplicationIconImage:` below.
            if offscreen_windows() {
                let offscreen =
                    winit::dpi::LogicalPosition::new(OFFSCREEN_X, window_origin.y.0 as f64);
                attributes = attributes.with_active(false).with_position(offscreen);
            } else if background_windows() {
                // Created hidden, sent to the back, then shown: winit's first show of a window
                // created inactive is SW_SHOWNOACTIVATE, so it never comes in front.
                attributes = attributes.with_active(false).with_visible(false);
            }

            if let Some(ref icon) = options.app_icon {
                match winit::window::Icon::from_rgba(icon.rgba.clone(), icon.width, icon.height) {
                    Ok(winit_icon) => attributes = attributes.with_window_icon(Some(winit_icon)),
                    Err(err) => log::warn!("Failed to set window icon: {err}"),
                }
            }

            // macOS Dock icon — must be set via NSApp, not winit.
            #[cfg(target_os = "macos")]
            if let Some(ref icon) = options.app_icon {
                set_macos_dock_icon(icon);
            }

            #[cfg(target_os = "macos")]
            if use_client_decorations {
                let appears_transparent = options
                    .titlebar
                    .as_ref()
                    .map(|t| t.appears_transparent)
                    .unwrap_or(true);
                attributes = attributes
                    .with_decorations(true)
                    .with_title_hidden(true)
                    .with_titlebar_transparent(appears_transparent)
                    .with_fullsize_content_view(true);
            }

            // On Linux, winit reads the app id / WM_CLASS from the window
            // attributes at creation time; there is no post-creation setter in
            // winit 0.30. Both the Wayland and X11 `with_name` extension traits
            // write the same `platform_specific.name` field, so a single call
            // covers both backends. X11 also requires WM_CLASS to be set before
            // the window is mapped (ICCCM), which this guarantees.
            #[cfg(target_os = "linux")]
            if let Some(app_id) = options.app_id.as_ref() {
                use winit::platform::wayland::WindowAttributesExtWayland;
                attributes = attributes.with_name(app_id.clone(), app_id.clone());
            }

            let winit_window = event_loop
                .create_window(attributes)
                .context("the system refused to create a window")?;
            #[cfg(target_os = "macos")]
            configure_live_resize_view(&winit_window);
            let window_id = winit_window.id();

            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            window.0.accessibility.replace(Some(accesskit_winit::Adapter::with_event_loop_proxy(
                event_loop, &winit_window, self.event_loop_proxy.clone(),
            )));
            // The GPU was chosen before there was a window to present to. Only
            // the first window can move everything to another one.
            #[cfg(not(target_family = "wasm"))]
            if app_state.windows.is_empty()
                && let Some(context) = self.wgpu_context.get()
                && let Some(replacement) =
                    presentable_context(&context, &self.wgpu_options, &winit_window)
            {
                self.wgpu_context.set(replacement.clone());
                window.use_context(replacement);
            }
            window.initialize(winit_window)?;
            app_state.windows.insert(window_id, window.clone());
            app_state.window_handles.insert(window_id, handle);
            if background_windows() && !offscreen_windows() {
                send_window_to_back(window.window());
                if options.show {
                    window.window().set_visible(true);
                    send_window_to_back(window.window());
                }
            }
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            if options.show && (!background_windows() || offscreen_windows()) {
                window.window().set_visible(true);
            }
            if options.focus && !quiet_windows() {
                window.window().focus_window();
            }
            window.window().request_redraw();
            Ok(())
        })
        .context("open_window called outside of main thread event loop")??;

        Ok(Box::new(window))
    }

    fn window_appearance(&self) -> crate::WindowAppearance {
        crate::WindowAppearance::default()
    }

    fn open_url(&self, url: &str) {
        #[cfg(not(target_family = "wasm"))]
        if let Err(err) = ::open::that_detached(url) {
            log::error!("failed to open_url {url:?}: {err:?}");
        }
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.callbacks.on_open_urls.set(Some(callback));
        #[cfg(target_os = "macos")]
        if let Err(error) = self.event_loop_proxy.send_event(CrossEvent::OpenUrls(Vec::new())) {
            log::error!("failed to queue pending macOS open URLs: {error}");
        }
    }

    fn register_url_scheme(&self, _url: &str) -> crate::Task<anyhow::Result<()>> {
        crate::Task::ready(Err(anyhow::anyhow!(
            "register_url_scheme is not yet implemented on this platform"
        )))
    }

    fn prompt_for_paths(
        &self,
        options: crate::PathPromptOptions,
    ) -> futures::channel::oneshot::Receiver<anyhow::Result<Option<Vec<std::path::PathBuf>>>> {
        let (sender, receiver) = futures::channel::oneshot::channel();

        #[cfg(not(target_family = "wasm"))]
        {
            enum PickType {
                File,
                Folder,
            }
            // rfd does not support picking either/both files and directories. The gpui api is not clear on how various platforms should handle the options.
            let pick_type = match (options.files, options.directories) {
                (true, false) => PickType::File,
                (false, true) => PickType::Folder,
                _ => {
                    let _ = sender.send(Err(anyhow::anyhow!("CrossPlatform::prompt_for_paths must be configured to select either files or directories. \
                          Platform does not support neither nor both being configured (must choose exactly one of them).")));
                    return receiver;
                }
            };

            let mut dialog = rfd::AsyncFileDialog::new();

            // Diverging from gpui implementation, where the prompt is the button. rfd doesnt support this and the gpui doesnt support an explicit title (unlike prompt_for_new_path).
            // So we hijack the prompt to use it as the title.
            dialog = match options.prompt {
                Some(prompt) => dialog.set_title(prompt),
                None => dialog.set_title(match pick_type {
                    PickType::File => "Open File",
                    PickType::Folder => "Open Folder",
                }),
            };

            let task = self.foreground_executor().spawn(async move {
                let selection = match options.multiple {
                    false => {
                        let file_handle = match pick_type {
                            PickType::File => dialog.pick_file().await,
                            PickType::Folder => dialog.pick_folder().await,
                        };
                        file_handle.map(|handle| vec![handle])
                    }
                    true => match pick_type {
                        PickType::File => dialog.pick_files().await,
                        PickType::Folder => dialog.pick_folders().await,
                    },
                };
                let _ = match selection {
                    None => sender.send(Ok(None)),
                    Some(handles) => {
                        let paths = handles
                            .into_iter()
                            .map(|handle| handle.path().to_owned())
                            .collect();
                        sender.send(Ok(Some(paths)))
                    }
                };
            });
            task.detach();
        } // #[cfg(not(target_family = "wasm"))]

        receiver
    }

    fn prompt_for_new_path(
        &self,
        directory: &std::path::Path,
        suggested_name: Option<&str>,
    ) -> futures::channel::oneshot::Receiver<anyhow::Result<Option<std::path::PathBuf>>> {
        let (sender, receiver) = futures::channel::oneshot::channel();

        #[cfg(not(target_family = "wasm"))]
        {
            let mut dialog = rfd::AsyncFileDialog::new();
            dialog = dialog.set_title("Save File");
            dialog = dialog.set_directory(directory);
            if let Some(file_name) = suggested_name {
                dialog = dialog.set_file_name(file_name);
            }
            let task = self.foreground_executor().spawn(async move {
                let selection = dialog.save_file().await;
                let path = selection.map(|handle| handle.path().to_owned());
                let _ = sender.send(Ok(path));
            });
            task.detach();
        }

        receiver
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        // rfd does not support the capability for a user to select both files and folders in the same AsyncFileDialog.
        false
    }

    fn reveal_path(&self, path: &std::path::Path) {
        #[cfg(not(target_family = "wasm"))]
        if let Err(err) = opener::reveal(path) {
            let fallback_path = if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            if let Err(fallback_err) = ::open::that_detached(fallback_path) {
                log::error!(
                    "failed to reveal path {path:?}: {err:?}; fallback open failed for {fallback_path:?}: {fallback_err:?}"
                );
            } else {
                log::warn!(
                    "failed to reveal path {path:?} ({err:?}); opened {fallback_path:?} instead"
                );
            }
        }
    }

    fn open_with_system(&self, path: &std::path::Path) {
        #[cfg(not(target_family = "wasm"))]
        if let Err(err) = ::open::that_detached(path) {
            log::error!("failed to open_with_system {path:?}: {err:?}");
        }
    }

    fn on_quit(&self, callback: Box<dyn FnMut()>) {
        self.callbacks.on_quit.set(Some(callback));
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        self.callbacks.on_reopen.set(Some(callback));
    }

    fn enable_single_instance(&self, app_id: &str) -> anyhow::Result<()> {
        CrossPlatform::enable_single_instance(self, app_id)
    }

    fn set_menus(&self, menus: Vec<crate::Menu>, _keymap: &crate::Keymap) {
        let owned_menus = menus.into_iter().map(crate::Menu::owned).collect();
        *self.menus.borrow_mut() = Some(owned_menus);
    }

    fn get_menus(&self) -> Option<Vec<crate::OwnedMenu>> {
        self.menus.borrow().clone()
    }

    fn set_dock_menu(&self, menu: Vec<crate::MenuItem>, _keymap: &crate::Keymap) {
        *self.dock_menu.borrow_mut() = menu.into_iter().map(crate::MenuItem::owned).collect();
    }

    fn perform_dock_menu_action(&self, action: usize) {
        let selected_action = {
            let dock_menu = self.dock_menu.borrow();
            let mut index = action;
            find_action_at_index(&dock_menu, &mut index).map(|action| action.boxed_clone())
        };

        let Some(selected_action) = selected_action else {
            log::warn!("dock menu action index {action} is out of range");
            return;
        };

        if let Some(mut callback) = self.callbacks.on_app_menu_action.take() {
            callback(selected_action.as_ref());
            self.callbacks.on_app_menu_action.set(Some(callback));
        }
    }

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn crate::Action)>) {
        self.callbacks.on_app_menu_action.set(Some(callback));
    }

    fn on_will_open_app_menu(&self, callback: Box<dyn FnMut()>) {
        self.callbacks.on_will_open_app_menu.set(Some(callback));
    }

    fn on_validate_app_menu_command(&self, callback: Box<dyn FnMut(&dyn crate::Action) -> bool>) {
        self.callbacks
            .on_validate_app_menu_command
            .set(Some(callback));
    }

    fn app_path(&self) -> anyhow::Result<std::path::PathBuf> {
        Ok(std::env::current_exe()?)
    }

    fn path_for_auxiliary_executable(&self, _name: &str) -> anyhow::Result<std::path::PathBuf> {
        Err(anyhow::anyhow!(
            "path_for_auxiliary_executable is not yet implemented on this platform"
        ))
    }

    fn set_cursor_style(&self, style: crate::CursorStyle) {
        use winit::window::CursorIcon;
        let icon = match style {
            crate::CursorStyle::Arrow => CursorIcon::Default,
            crate::CursorStyle::IBeam => CursorIcon::Text,
            crate::CursorStyle::Crosshair => CursorIcon::Crosshair,
            crate::CursorStyle::ClosedHand => CursorIcon::Grabbing,
            crate::CursorStyle::OpenHand => CursorIcon::Grab,
            crate::CursorStyle::PointingHand => CursorIcon::Pointer,
            crate::CursorStyle::ResizeLeft => CursorIcon::WResize,
            crate::CursorStyle::ResizeRight => CursorIcon::EResize,
            crate::CursorStyle::ResizeLeftRight => CursorIcon::EwResize,
            crate::CursorStyle::ResizeUp => CursorIcon::NResize,
            crate::CursorStyle::ResizeDown => CursorIcon::SResize,
            crate::CursorStyle::ResizeUpDown => CursorIcon::NsResize,
            crate::CursorStyle::ResizeUpLeftDownRight => CursorIcon::NwseResize,
            crate::CursorStyle::ResizeUpRightDownLeft => CursorIcon::NeswResize,
            crate::CursorStyle::ResizeColumn => CursorIcon::ColResize,
            crate::CursorStyle::ResizeRow => CursorIcon::RowResize,
            crate::CursorStyle::IBeamCursorForVerticalLayout => CursorIcon::VerticalText,
            crate::CursorStyle::DragLink => CursorIcon::Alias,
            crate::CursorStyle::DragCopy => CursorIcon::Copy,
            crate::CursorStyle::ContextualMenu => CursorIcon::ContextMenu,
            crate::CursorStyle::OperationNotAllowed => CursorIcon::NotAllowed,
            crate::CursorStyle::None => {
                with_active_context(&self.active_context, |_, app_state| {
                    if let Some(wid) = app_state.hovered_window_id.get() {
                        if let Some(window) = app_state.windows.get(&wid) {
                            window.window().set_cursor_visible(false);
                        }
                    }
                });
                return;
            }
        };
        with_active_context(&self.active_context, |_, app_state| {
            if let Some(wid) = app_state.hovered_window_id.get() {
                if let Some(window) = app_state.windows.get(&wid) {
                    window.window().set_cursor_visible(true);
                    window.window().set_cursor(icon);
                }
            }
        });
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            return true;
        }
        #[cfg(not(target_os = "macos"))]
        false
    }

    fn write_to_clipboard(&self, item: crate::ClipboardItem) {
        #[cfg(not(target_family = "wasm"))]
        {
            let Some(contents) = system_clipboard_contents(&item) else {
                log::warn!(
                    "clipboard item contains no supported representations"
                );
                return;
            };
            if let Some(clipboard) = &self.clipboard {
                match clipboard.set(contents) {
                    Ok(()) => {
                        // clipboard-rs does not check NSPasteboardItem::setData's
                        // return value, so verify that custom representations survived.
                        #[cfg(target_os = "macos")]
                        for entry in item.entries() {
                            if let crate::ClipboardEntry::Custom { format, data } = entry {
                                match clipboard.get_buffer(format.native_name()) {
                                    Ok(stored) if stored.as_slice() == data.as_slice() => {}
                                    Ok(_) => log::warn!(
                                        "clipboard data changed during write for {}",
                                        format.native_name()
                                    ),
                                    Err(error) => log::warn!(
                                        "clipboard data was not preserved during write for {}: {error}",
                                        format.native_name(),
                                    ),
                                }
                            }
                        }
                        return;
                    }
                    Err(error) => {
                        log::warn!(
                            "failed to write clipboard contents; falling back to plain text: {error}"
                        );
                    }
                }
            }
            let Some(text) = item.text() else {
                log::warn!(
                    "cannot write clipboard images or custom data without native clipboard support"
                );
                return;
            };

            #[cfg(target_os = "linux")]
            std::thread::spawn(move || {
                use arboard::SetExtLinux as _;
                let result = (|| -> Result<(), arboard::Error> {
                    let mut clipboard = ArboardClipboard::new()?;
                    clipboard.set().wait().text(text)?;
                    Ok(())
                })();
                if let Err(error) = result {
                    log::warn!("failed to write plain-text clipboard fallback: {error}");
                }
            });

            #[cfg(not(target_os = "linux"))]
            match ArboardClipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
                Ok(()) => {}
                Err(error) => log::warn!("failed to write plain-text clipboard fallback: {error}"),
            }
        }
    }

    fn read_from_clipboard(
        &self,
        _formats: &[crate::ClipboardFormat],
    ) -> Option<crate::ClipboardItem> {
        #[cfg(not(target_family = "wasm"))]
        {
            let formats = _formats;
            if let Some(clipboard) = &self.clipboard {
                let mut contents = Vec::new();
                match clipboard.get_text() {
                    Ok(text) => contents.push(ClipboardContent::Text(text)),
                    Err(error) => {
                        // Empty and non-text selections are normal during paste
                        // availability checks. Custom data may exist without text.
                        if clipboard.has(ContentFormat::Text) {
                            log::warn!("failed to read clipboard text: {error}");
                        }
                    }
                }
                for format in formats {
                    let name = format.native_name();
                    if clipboard.has(ContentFormat::Other(name.to_owned())) {
                        match clipboard.get_buffer(name) {
                            Ok(data) => {
                                contents.push(ClipboardContent::Other(name.to_owned(), data))
                            }
                            Err(error) => {
                                log::warn!("failed to read clipboard format {name}: {error}")
                            }
                        }
                    }
                }
                if clipboard.has(ContentFormat::Image) {
                    match clipboard.get_image() {
                        Ok(image) => contents.push(ClipboardContent::Image(image)),
                        Err(error) => log::warn!("failed to read clipboard image: {error}"),
                    }
                }
                return clipboard_item_from_contents(contents, formats);
            }

            match ArboardClipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
                Ok(text) => Some(crate::ClipboardItem::new_string(text)),
                Err(arboard::Error::ContentNotAvailable) => None,
                Err(error) => {
                    log::warn!("failed to read plain-text clipboard fallback: {error}");
                    None
                }
            }
        }
        #[cfg(target_family = "wasm")]
        {
            None
        }
    }

    fn write_credentials(
        &self,
        _url: &str,
        _username: &str,
        _password: &[u8],
    ) -> crate::Task<anyhow::Result<()>> {
        crate::Task::ready(Err(anyhow::anyhow!(
            "write_credentials is not yet implemented on this platform"
        )))
    }

    fn read_credentials(
        &self,
        _url: &str,
    ) -> crate::Task<anyhow::Result<Option<(String, Vec<u8>)>>> {
        crate::Task::ready(Err(anyhow::anyhow!(
            "read_credentials is not yet implemented on this platform"
        )))
    }

    fn delete_credentials(&self, _url: &str) -> crate::Task<anyhow::Result<()>> {
        crate::Task::ready(Err(anyhow::anyhow!(
            "delete_credentials is not yet implemented on this platform"
        )))
    }

    fn keyboard_layout(&self) -> Box<dyn crate::PlatformKeyboardLayout> {
        Box::new(CrossKeyboardLayout)
    }

    fn keyboard_mapper(&self) -> Rc<dyn crate::PlatformKeyboardMapper> {
        Rc::new(DummyKeyboardMapper)
    }

    fn on_keyboard_layout_change(&self, _callback: Box<dyn FnMut()>) {
        // TODO(mdeand): Is this possible to implement in a cross-platform way?
    }
}

impl AppState {
    /// After a device loss (a driver reset, a removed GPU), make a new
    /// context and move every window onto it. Until a device can be had --
    /// the GPU may still be resetting -- this retries once a second and the
    /// windows draw nothing.
    #[cfg(not(target_family = "wasm"))]
    fn recover_lost_device(&mut self) {
        let Some(context) = self.wgpu_context.get() else {
            return;
        };
        if !context.is_lost()
            || self
                .last_device_attempt
                .is_some_and(|attempt| attempt.elapsed() < DEVICE_RETRY_INTERVAL)
        {
            return;
        }
        let context = match WgpuContext::new(&self.wgpu_options) {
            Ok(context) => Arc::new(context),
            Err(error) => {
                log::warn!("No GPU device to replace the lost one yet: {error:#}");
                self.last_device_attempt = Some(Instant::now());
                return;
            }
        };
        // The new one was chosen without a window too.
        let context = (self.windows.values().next())
            .and_then(|window| {
                presentable_context(&context, &self.wgpu_options, window.window())
            })
            .unwrap_or(context);
        log::info!(
            "GPU device replaced; rebuilding {} window(s) on it",
            self.windows.len()
        );
        self.last_device_attempt = None;
        self.wgpu_context.set(context.clone());
        for window in self.windows.values() {
            window.rebuild_on(context.clone());
        }
    }

    #[cfg(target_os = "macos")]
    fn flush_open_urls(&self) {
        if !self.launched {
            return;
        }
        if let Some(mut callback) = self.callbacks.on_open_urls.take() {
            let urls = std::mem::take(&mut *self.callbacks.pending_open_urls.borrow_mut());
            if !urls.is_empty() {
                callback(urls);
            }
            self.callbacks.on_open_urls.set(Some(callback));
        }
    }

    fn set_active_context(&mut self, event_loop: &ActiveEventLoop) {
        let app_state = self as *mut AppState;
        self.active_context
            .set(Some((event_loop as *const _, app_state)));
    }

    fn clear_active_context(&self) {
        self.active_context.set(None);
    }

    fn synthesize_device_mouse_up(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        mouse_button: MouseButton,
    ) {
        self.pressed_button = None;
        self.set_active_context(event_loop);
        if let Some(window) = self.windows.get(&window_id) {
            let position = window.0.state.mouse_position.get();
            let modifiers = self.current_modifiers;
            let platform_event = PlatformInput::MouseUp(MouseUpEvent {
                button: mouse_button,
                position,
                modifiers,
                click_count: self.click_state.current_count,
            });
            window
                .0
                .state
                .callbacks
                .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                    cb(platform_event.clone());
                });
        }
        self.clear_active_context();
    }

    /// What the threaded compositor asked of the UI thread: redraw a window
    /// (its frame was taken while it waited, or feedback arrived), give one a
    /// new renderer, drop released windows. Re-raises a compositor panic.
    fn service_compositor(&mut self) {
        let service = self.compositor.service();
        if service.redraw.is_empty() && service.need_renderer.is_empty() {
            return;
        }
        for window in self.windows.values() {
            let key = window.0.compositor_key;
            if service.need_renderer.contains(&key) {
                window.rebuild_renderer();
            }
            if service.redraw.contains(&key) {
                window.window().request_redraw();
            }
        }
    }

    fn drain_main_queue(&mut self) {
        wgpui_scope!("Main: drain foreground task queue");
        while let Ok(Some(runnable)) = self.main_rx.try_pop() {
            match runnable {
                RunnableVariant::Compat(runnable) => {
                    wgpui_scope!("Main: foreground task (untracked spawn site)");
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::SpawnedUntracked);
                    runnable.run();
                }
                RunnableVariant::Meta(runnable) => {
                    // Label each task with the `file:line` that spawned it, so
                    // a slow poll on the UI thread names its owner.
                    let location = runnable.metadata().location;
                    let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Spawned(location));
                    wgpui_scope_dyn!(format!(
                        "Main: foreground task @ {}:{}",
                        location.file(),
                        location.line()
                    ));
                    runnable.run();
                }
            }
        }
    }
}

impl winit::application::ApplicationHandler<CrossEvent> for AppState {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, _cause: winit::event::StartCause) {
        // Ends the OS-wait span opened at the end of the previous `about_to_wait`.
        drop(self.idle_scope.take());
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: CrossEvent) {
        self.ran_since_wait = true;
        wgpui_scope!("Main: user_event");
        let _ui_work = crate::ui_work::enter(crate::ui_work::UiWork::Stage("Main: user_event"));
        #[cfg(target_family = "wasm")]
        web_sys::console::log_1(&"WGPUI: user_event".into());
        self.set_active_context(event_loop);

        match event {
            #[cfg(target_os = "macos")]
            CrossEvent::OpenUrls(urls) => {
                self.callbacks.pending_open_urls.borrow_mut().extend(urls);
                self.flush_open_urls();
            }
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            CrossEvent::Accessibility(event) => {
                if let Some(window) = self.windows.get(&event.window_id) {
                    let callbacks = &window.0.state.callbacks;
                    use crate::accessibility::AccessibilityRequest;
                    let request = match event.window_event {
                        accesskit_winit::WindowEvent::InitialTreeRequested => {
                            Some(AccessibilityRequest::InitialTree)
                        }
                        accesskit_winit::WindowEvent::ActionRequested(request) => {
                            Some(AccessibilityRequest::Action(request))
                        }
                        accesskit_winit::WindowEvent::AccessibilityDeactivated => None,
                    };
                    if let Some(request) = request {
                        callbacks.invoke_mut(&callbacks.on_accessibility_request, |callback| {
                            callback(request)
                        });
                    }
                }
            }
            CrossEvent::WakeUp => {
                #[cfg(target_family = "wasm")]
                web_sys::console::log_1(&"WGPUI: WakeUp received".into());
                // After async WGPU init completes, run the deferred callback
                // within a valid ActiveEventLoop context.
                #[cfg(target_family = "wasm")]
                if self.wgpu_context.get().is_some() {
                    web_sys::console::log_1(
                        &"WGPUI: WGPU ready, calling on_finish_launching".into(),
                    );
                    if let Some(cb) = self.on_finish_launching.take() {
                        cb();
                    } else if let Some(mut callback) = self.callbacks.on_reopen.take() {
                        callback();
                        self.callbacks.on_reopen.set(Some(callback));
                    }
                    self.clear_active_context();
                    return;
                }
                self.drain_main_queue();
            }
            CrossEvent::SurfacePresent(window_id) => {
                if let Some(window) = self.windows.get(&window_id) {
                    window.window().request_redraw();
                }
            }
            CrossEvent::SingleInstanceActivated => {
                if let Some(mut callback) = self.callbacks.on_reopen.take() {
                    callback();
                    self.callbacks.on_reopen.set(Some(callback));
                }
            }
            CrossEvent::CloseWindow(window_id) => {
                self.windows.remove(&window_id);
                self.window_handles.remove(&window_id);
                if self.active_window_id.get() == Some(window_id) {
                    self.active_window_id.set(None);
                }
            }
            CrossEvent::Compositor => self.service_compositor(),
        }

        self.clear_active_context();
    }

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        wgpui_scope!("Main: device_event");
        if let winit::event::DeviceEvent::Button { button, state } = event {
            if let Some(mouse_button) = device_button_to_gpui(button) {
                self.ran_since_wait = true;
                if crate::window::debug_mouse() {
                    eprintln!(
                        "[WGPUI] DeviceEvent Button {} {:?} pressed_button={:?}",
                        button, state, self.pressed_button
                    );
                }

                match state {
                    winit::event::ElementState::Pressed => {
                        // Synthesize release if a prior press is still pending
                        // (WindowEvent::MouseInput release was not delivered).
                        let mouse_up_to_synthesize =
                            self.hovered_window_id.get().and_then(|window_id| {
                                let pending = self.pending_releases.get_mut(&window_id)?;
                                let removed = pending.remove(&mouse_button);
                                if pending.is_empty() {
                                    self.pending_releases.remove(&window_id);
                                }
                                removed.then_some(window_id)
                            });

                        if let Some(window_id) = mouse_up_to_synthesize {
                            self.synthesize_device_mouse_up(event_loop, window_id, mouse_button);
                        }

                        self.pressed_button = Some(mouse_button);
                        if let Some(window_id) = self.hovered_window_id.get() {
                            self.pending_releases
                                .entry(window_id)
                                .or_default()
                                .insert(mouse_button);
                        }
                        if matches!(mouse_button, MouseButton::Navigate(_)) {
                            self.set_active_context(event_loop);
                            if let Some(window_id) = self.hovered_window_id.get() {
                                if let Some(window) = self.windows.get(&window_id) {
                                    let position = window.0.state.mouse_position.get();
                                    let modifiers = self.current_modifiers;
                                    let platform_event = PlatformInput::MouseDown(MouseDownEvent {
                                        button: mouse_button,
                                        position,
                                        modifiers,
                                        click_count: 1,
                                        first_mouse: false,
                                    });
                                    window.0.state.callbacks.invoke_mut(
                                        &window.0.state.callbacks.on_input,
                                        |cb| {
                                            cb(platform_event.clone());
                                        },
                                    );
                                }
                            }
                            self.clear_active_context();
                        }
                    }
                    winit::event::ElementState::Released => {
                        if let Some(window_id) = self.hovered_window_id.get() {
                            if let Some(pending) = self.pending_releases.get_mut(&window_id) {
                                pending.remove(&mouse_button);
                                if pending.is_empty() {
                                    self.pending_releases.remove(&window_id);
                                }
                            }
                        }
                        if self.pressed_button == Some(mouse_button) {
                            self.pressed_button = None;

                            // IMPORTANT: set_active_context must be called here so that any
                            // cx.open_window() calls triggered by the click handler have a valid
                            // event loop reference (without it they silently fail).
                            self.set_active_context(event_loop);
                            if let Some(window_id) = self.hovered_window_id.get() {
                                if let Some(window) = self.windows.get(&window_id) {
                                    let position = window.0.state.mouse_position.get();
                                    let modifiers = self.current_modifiers;
                                    let platform_event = PlatformInput::MouseUp(MouseUpEvent {
                                        button: mouse_button,
                                        position,
                                        modifiers,
                                        click_count: self.click_state.current_count,
                                    });
                                    window.0.state.callbacks.invoke_mut(
                                        &window.0.state.callbacks.on_input,
                                        |cb| {
                                            cb(platform_event.clone());
                                        },
                                    );
                                }
                            }
                            self.clear_active_context();
                        }
                    }
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Explicit guard (dropped before the idle span opens below): the idle span
        // outlives this function, so both being live on the profiler's LIFO
        // stack at once made their names swap.
        let about_to_wait_scope = crate::render_stats::external_scope("Main: about_to_wait");
        let about_to_wait_work =
            crate::ui_work::enter(crate::ui_work::UiWork::Stage("Main: about_to_wait"));
        self.set_active_context(event_loop);

        self.drain_main_queue();
        self.service_compositor();
        #[cfg(not(target_family = "wasm"))]
        self.recover_lost_device();

        // Sleep until an event arrives, unless a window wants a frame. Anything
        // that could make one want it ran on this thread, inside an event, so
        // asking here misses nothing.
        //
        // `request_redraw()` is itself an event: it wakes the loop whatever
        // `ControlFlow` says. What bounds a window that wants every frame is
        // how often it is asked to redraw (`last_redraw_requested_at`), which
        // also folds a burst of resize events into one relayout.
        let now = Instant::now();
        let mut next_wake = now + IDLE_WAKE_INTERVAL;
        #[cfg(target_os = "windows")]
        if !self.hovered_external_paths.is_empty()
            && let Some(window_id) = self.hovered_window_id.get()
            && let Some(window) = self.windows.get(&window_id)
        {
            // Windows sends no move during a drag from outside: ask for it.
            next_wake = next_wake.min(now + FRAME_POLL_INTERVAL);
            self.ran_since_wait = true;
            let previous_position = window.0.state.mouse_position.get();
            let position = window.external_drag_position();
            if position != previous_position {
                let event = PlatformInput::FileDrop(FileDropEvent::Pending { position });
                window.0.state.callbacks.invoke_mut(
                    &window.0.state.callbacks.on_input,
                    |callback| {
                        callback(event.clone());
                    },
                );
            }
        }

        #[cfg(target_os = "windows")]
        for window in self.windows.values() {
            window.dispatch_touchpad(self.current_modifiers);
            if window.touchpad_active() {
                self.ran_since_wait = true;
                next_wake = next_wake.min(now + FRAME_POLL_INTERVAL);
            }
        }

        // All of them before any window is asked: one window's watch can make
        // another want a frame.
        let ran = std::mem::take(&mut self.ran_since_wait);
        for window in self.windows.values() {
            if let Some(again) = window.watch_for_changes(ran) {
                next_wake = next_wake.min(now + again);
            }
        }

        for window in self.windows.values() {
            if !window.wants_frame() {
                continue;
            }
            let last_requested_at = &window.0.state.last_redraw_requested_at;
            let due_at = last_requested_at
                .get()
                .map_or(now, |last| last + FRAME_POLL_INTERVAL);
            // Withholding frame credit alone still wakes the UI at the frame poll rate.
            let due_at = window.occluded_until().map_or(due_at, |retry| due_at.max(retry));
            if due_at <= now {
                last_requested_at.set(Some(now));
                next_wake = next_wake.min(now + FRAME_POLL_INTERVAL);
                // Suspected hidden cost: `about_to_wait` totalled ~20% of the UI
                // thread with no children, and this OS call is the only real work.
                wgpui_scope!("Main: about_to_wait request_redraw (OS call)");
                window.window().request_redraw();
            } else {
                next_wake = next_wake.min(due_at);
            }
        }

        self.clear_active_context();

        event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(next_wake.into()));

        drop(about_to_wait_work);
        drop(about_to_wait_scope);

        // From here until `new_events` the thread is parked in the OS waiting for
        // an event or the WaitUntil deadline. Making that visible is what tells
        // "the UI thread was busy" apart from "the UI thread was asleep".
        self.idle_scope =
            crate::render_stats::external_scope("Main: event loop idle (waiting for OS event)");
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {}

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Stop the compositor thread (a bounded wait). It drops every
        // renderer and swapchain first and hands the windows back to be
        // dropped here, on their own thread.
        self.compositor.shutdown();
    }

    fn memory_warning(&mut self, _event_loop: &ActiveEventLoop) {}

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_family = "wasm")]
        web_sys::console::log_1(&"WGPUI: resumed fired".into());
        self.set_active_context(event_loop);

        #[cfg(target_family = "wasm")]
        {
            use wasm_bindgen::JsCast;
            if self.wgpu_context.get().is_none() {
                web_sys::console::log_1(&"WGPUI: WGPU not ready, starting async init".into());
                // WGPU context not yet initialized — do it asynchronously.
                // The wgpu_context slot is shared with CrossPlatform, so once
                // set here, open_window() on the platform side finds it.
                let wgpu_ctx = self.wgpu_context.clone();
                let wgpu_opts = self.wgpu_options.clone();
                let proxy = self.proxy.clone();
                // Use setTimeout(0) instead of spawn_local because winit's
                // throw-based control flow would abort microtask processing.
                let closure = wasm_bindgen::prelude::Closure::once({
                    let wgpu_ctx = wgpu_ctx.clone();
                    let wgpu_opts_clone = wgpu_opts.clone();
                    move || {
                        web_sys::console::log_1(
                            &"WGPUI: async WGPU init starting via setTimeout".into(),
                        );
                        wasm_bindgen_futures::spawn_local(async move {
                            match WgpuContext::new_async(&wgpu_opts_clone).await {
                                Ok(ctx) => {
                                    web_sys::console::log_1(&"WGPUI: async WGPU init OK".into());
                                    wgpu_ctx.set(Arc::new(ctx));
                                }
                                Err(e) => {
                                    let msg = format!("WGPUI: WASM WGPU init failed: {e}");
                                    web_sys::console::log_1(&msg.into());
                                    return;
                                }
                            }
                            web_sys::console::log_1(&"WGPUI: sending WakeUp".into());
                            let _ = proxy.send_event(CrossEvent::WakeUp);
                        });
                    }
                });
                if let Some(window) = web_sys::window() {
                    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                        closure.as_ref().unchecked_ref(),
                        0,
                    );
                    closure.forget();
                }
                self.clear_active_context();
                return;
            }
        }

        if let Some(on_finish_launching) = self.on_finish_launching.take() {
            on_finish_launching();
        } else if let Some(mut callback) = self.callbacks.on_reopen.take() {
            callback();
            self.callbacks.on_reopen.set(Some(callback));
        }

        #[cfg(target_os = "macos")]
        {
            self.launched = true;
            self.flush_open_urls();
        }

        self.clear_active_context();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: winit::event::WindowEvent,
    ) {
        self.ran_since_wait = true;
        // One span per winit event, named by kind; everything the event causes
        // (input dispatch, resize, redraw) nests underneath.
        let _window_event_scope =
            crate::render_stats::external_scope(window_event_span_name(&event));
        let _ui_work =
            crate::ui_work::enter(crate::ui_work::UiWork::Stage(window_event_span_name(&event)));
        self.set_active_context(event_loop);

        let Some(window) = self.windows.get(&window_id) else {
            return;
        };

        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        if let Some(adapter) = window.0.accessibility.borrow_mut().as_mut() {
            adapter.process_event(window.window(), &event);
        }

        match event {
            winit::event::WindowEvent::HoveredFile(path) => {
                self.hovered_window_id.set(Some(window_id));
                if !self.hovered_external_paths.iter().any(|p| p == &path) {
                    self.hovered_external_paths.push(path);
                }

                let position = window.external_drag_position();

                // Start external drag once with all currently known hovered paths.
                if self.hovered_external_paths.len() == 1 {
                    let platform_event = PlatformInput::FileDrop(FileDropEvent::Entered {
                        position,
                        paths: ExternalPaths(self.hovered_external_paths.clone().into()),
                    });

                    window
                        .0
                        .state
                        .callbacks
                        .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                            cb(platform_event.clone());
                        });
                }
            }

            winit::event::WindowEvent::HoveredFileCancelled => {
                self.hovered_external_paths.clear();

                let platform_event = PlatformInput::FileDrop(FileDropEvent::Exited);

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                        cb(platform_event.clone());
                    });
            }

            winit::event::WindowEvent::DroppedFile(path) => {
                let position = window.external_drag_position();
                // Some backends may emit drop without prior hover events.
                if self.hovered_external_paths.is_empty() {
                    self.hovered_external_paths.push(path);

                    let entered = PlatformInput::FileDrop(FileDropEvent::Entered {
                        position,
                        paths: ExternalPaths(self.hovered_external_paths.clone().into()),
                    });

                    window
                        .0
                        .state
                        .callbacks
                        .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                            cb(entered.clone());
                        });
                }

                let submit = PlatformInput::FileDrop(FileDropEvent::Submit { position });

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                        cb(submit.clone());
                    });

                self.hovered_external_paths.clear();
            }

            winit::event::WindowEvent::Resized(physical_size) => {
                if physical_size.width == 0 || physical_size.height == 0 {
                    return;
                }

                window.0.state.resize_detector.on_resize_event();
                window.window().request_redraw();
                let scale_factor = window.scale_factor();

                // Inline: the swapchain is reconfigured now. Threaded: the
                // compositor is held until the frame for this size is posted,
                // so it never shows the old layout at the new size.
                #[cfg(target_os = "windows")]
                window.0.compositor.begin_resize(window.0.compositor_key);
                window.resized(physical_size);
                let size = crate::Size {
                    width: crate::Pixels(physical_size.width as f32 / scale_factor),
                    height: crate::Pixels(physical_size.height as f32 / scale_factor),
                };

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_resize, |cb| {
                        cb(size, scale_factor);
                    });

                // Draw now and present before returning. The redraw requested
                // above arrives as WM_PAINT, which Windows delivers only when
                // the queue is otherwise empty: during a drag it can be many
                // sizes late.
                #[cfg(target_os = "windows")]
                {
                    window.request_frame(true);
                    window.0.compositor.finish_resize(window.0.compositor_key);
                }
            }

            winit::event::WindowEvent::Occluded(false) => {
                window.surface_revealed();
            }

            winit::event::WindowEvent::Moved(_) => {
                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_moved, |cb| {
                        cb();
                    });
            }

            winit::event::WindowEvent::Focused(active) => {
                if !active {
                    // Disable IME immediately on OS focus loss. Enabling is
                    // synchronized after a completed frame, once we know a
                    // focused text input handler is actually installed.
                    window.set_ime_allowed(false);
                }
                if active {
                    self.active_window_id.set(Some(window_id));
                } else if self.active_window_id.get() == Some(window_id) {
                    self.active_window_id.set(None);
                }
                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_active_status_change, |cb| {
                        cb(active)
                    });
            }

            winit::event::WindowEvent::ThemeChanged(_) => {
                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_appearance_changed, |cb| cb());
            }

            winit::event::WindowEvent::CloseRequested => {
                let should_close = window
                    .0
                    .state
                    .callbacks
                    .on_should_close
                    .take()
                    .map(|mut cb| {
                        let result = cb();
                        window.0.state.callbacks.on_should_close.set(Some(cb));
                        result
                    })
                    .unwrap_or(true);

                if should_close {
                    if let Some(cb) = window.0.state.callbacks.on_close.take() {
                        cb();
                    }
                    self.windows.remove(&window_id);
                    self.window_handles.remove(&window_id);
                    if self.active_window_id.get() == Some(window_id) {
                        self.active_window_id.set(None);
                    }
                }
            }

            winit::event::WindowEvent::RedrawRequested => {
                let physical_size = window.window().inner_size();
                if physical_size.width == 0 || physical_size.height == 0 {
                    return;
                }

                // `WGPUI_DEBUG_UI_STALL_MS`: a slow UI frame on purpose.
                crate::debug_ui_stall::maybe_stall();

                window.request_frame(false);
            }

            // On X11 and Windows, winit presses every key that is down when a
            // window gets the focus. That press was meant for another window.
            winit::event::WindowEvent::KeyboardInput {
                event,
                is_synthetic: true,
                ..
            } if event.state == winit::event::ElementState::Pressed => {}

            winit::event::WindowEvent::KeyboardInput { event, .. } => {
                #[cfg(not(target_family = "wasm"))]
                let native_text = {
                    use winit::platform::modifier_supplement::KeyEventExtModifierSupplement as _;
                    event.text_with_all_modifiers()
                };
                #[cfg(target_family = "wasm")]
                let native_text = event.text.as_deref();

                let modifiers = self.current_modifiers;
                let state = event.state;

                // Modifier keys make no keystroke, and winit's modifier state
                // does not say the side on most platforms: the physical key
                // does.
                let down = state == winit::event::ElementState::Pressed;
                if set_modifier_side(&mut self.modifier_sides, event.physical_key, down) {
                    let platform_event = PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                        modifiers,
                        capslock: Capslock::default(),
                        sides: Some(self.modifier_sides),
                    });
                    window
                        .0
                        .state
                        .callbacks
                        .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                            cb(platform_event.clone());
                        });
                }

                if matches!(event.logical_key, winit::keyboard::Key::Dead(_))
                    && state == winit::event::ElementState::Pressed
                    && let Some(mut input_handler) = window.0.state.input_handler.take()
                {
                    input_handler.invalidate_pending_key_input();
                    window.0.state.input_handler.replace(Some(input_handler));
                }

                if let Some(keystroke) =
                    winit_key_to_keystroke(&event.logical_key, modifiers, native_text)
                {
                    let (platform_event, key_char) = match state {
                        winit::event::ElementState::Pressed => (
                            PlatformInput::KeyDown(KeyDownEvent {
                                keystroke: keystroke.clone(),
                                is_held: event.repeat,
                                prefer_character_input: false,
                            }),
                            keystroke.key_char,
                        ),
                        winit::event::ElementState::Released => {
                            (PlatformInput::KeyUp(KeyUpEvent { keystroke }), None)
                        }
                    };

                    let result = match window.0.state.callbacks.on_input.take() {
                        Some(mut cb) => {
                            let result = cb(platform_event);
                            window.0.state.callbacks.on_input.set(Some(cb));
                            result
                        }
                        None => crate::DispatchEventResult {
                            propagate: true,
                            default_prevented: false,
                        },
                    };

                    // Key events carry text on most platforms. Wayland also
                    // sends direct text through its enabled text-input protocol,
                    // so that backend uses IME commits as its sole text source.
                    // The other backends reserve IME commits for compositions.
                    if result.propagate
                        && let Some(key_char) = key_char
                        && !matches!(text_input_backend(&window), TextInputBackend::Wayland)
                        && let Some(mut input_handler) = window.0.state.input_handler.take()
                    {
                        let composition = window.0.state.ime_composition.get();
                        if composition == ImeCompositionState::ClearedForCommit {
                            // Winit sends an empty preedit immediately before a
                            // commit. A new printable key before that commit
                            // means the preedit was cancelled instead.
                            window
                                .0
                                .state
                                .ime_composition
                                .set(ImeCompositionState::Idle);
                        }
                        if composition != ImeCompositionState::Composing {
                            input_handler.replace_text_in_range(None, &key_char);
                        }
                        window.0.state.input_handler.replace(Some(input_handler));
                    }
                }
            }

            winit::event::WindowEvent::ModifiersChanged(new_modifiers) => {
                let modifiers = winit_modifiers_to_gpui(new_modifiers.state());
                self.current_modifiers = modifiers;
                // A release that went elsewhere must not leave a side down.
                for side in [
                    &mut self.modifier_sides.left,
                    &mut self.modifier_sides.right,
                ] {
                    side.shift &= modifiers.shift;
                    side.control &= modifiers.control;
                    side.alt &= modifiers.alt;
                    side.platform &= modifiers.platform;
                }

                window.0.state.modifiers.set(modifiers);

                let platform_event = PlatformInput::ModifiersChanged(ModifiersChangedEvent {
                    modifiers,
                    capslock: Capslock::default(),
                    sides: Some(self.modifier_sides),
                });

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                        cb(platform_event.clone());
                    });
            }

            winit::event::WindowEvent::CursorEntered { .. } => {
                self.hovered_window_id.set(Some(window_id));
                let was_hovered = window.0.state.is_hovered.get();
                window.0.state.is_hovered.set(true);
                if !was_hovered {
                    window.0.state.callbacks.invoke_mut(
                        &window.0.state.callbacks.on_hover_status_change,
                        |cb| {
                            cb(true);
                        },
                    );
                }
            }
            winit::event::WindowEvent::CursorMoved { position, .. } => {
                self.hovered_window_id.set(Some(window_id));
                let was_hovered = window.0.state.is_hovered.get();
                window.0.state.is_hovered.set(true);
                if !was_hovered {
                    window.0.state.callbacks.invoke_mut(
                        &window.0.state.callbacks.on_hover_status_change,
                        |cb| {
                            cb(true);
                        },
                    );
                }
                let scale_factor = window.scale_factor();
                let position = point(
                    Pixels(position.x as f32 / scale_factor),
                    Pixels(position.y as f32 / scale_factor),
                );

                window.0.state.mouse_position.set(position);

                let platform_event = PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    pressed_button: self.pressed_button,
                    modifiers: self.current_modifiers,
                });

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                        cb(platform_event.clone());
                    });

                if !self.hovered_external_paths.is_empty() {
                    let file_drop_event =
                        PlatformInput::FileDrop(FileDropEvent::Pending { position });

                    window
                        .0
                        .state
                        .callbacks
                        .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                            cb(file_drop_event.clone());
                        });
                }
            }

            winit::event::WindowEvent::CursorLeft { .. } => {
                self.hovered_window_id.set(None);
                window.0.state.is_hovered.set(false);
                window.0.state.callbacks.invoke_mut(
                    &window.0.state.callbacks.on_hover_status_change,
                    |cb| {
                        cb(false);
                    },
                );
                let position = window.0.state.mouse_position.get();
                let platform_event = PlatformInput::MouseExited(MouseExitEvent {
                    position,
                    pressed_button: self.pressed_button,
                    modifiers: self.current_modifiers,
                });

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                        cb(platform_event.clone());
                    });
            }

            winit::event::WindowEvent::MouseInput { state, button, .. } => {
                let position = window.0.state.mouse_position.get();
                let mouse_button = winit_mouse_button_to_gpui(button);
                let modifiers = self.current_modifiers;

                if crate::window::debug_mouse() {
                    eprintln!(
                        "[WGPUI] macOS MouseInput {:?} {:?} @ {:?} hovered={} pressed_button={:?}",
                        state,
                        button,
                        position,
                        window.0.state.is_hovered.get(),
                        self.pressed_button,
                    );
                }

                match state {
                    winit::event::ElementState::Pressed => {
                        self.pressed_button = Some(mouse_button);

                        let click_count =
                            self.click_state
                                .update(mouse_button, position, Instant::now());

                        let platform_event = PlatformInput::MouseDown(MouseDownEvent {
                            button: mouse_button,
                            position,
                            modifiers,
                            click_count,
                            first_mouse: false,
                        });

                        window.0.state.callbacks.invoke_mut(
                            &window.0.state.callbacks.on_input,
                            |cb| {
                                cb(platform_event.clone());
                            },
                        );
                    }
                    winit::event::ElementState::Released => {
                        self.pressed_button = None;
                        if let Some(pending) = self.pending_releases.get_mut(&window_id) {
                            pending.remove(&mouse_button);
                            if pending.is_empty() {
                                self.pending_releases.remove(&window_id);
                            }
                        }
                        if mouse_button == MouseButton::Left {
                            window.window().request_redraw();
                        }

                        let platform_event = PlatformInput::MouseUp(MouseUpEvent {
                            button: mouse_button,
                            position,
                            modifiers,
                            click_count: self.click_state.current_count,
                        });

                        window.0.state.callbacks.invoke_mut(
                            &window.0.state.callbacks.on_input,
                            |cb| {
                                cb(platform_event.clone());
                            },
                        );
                    }
                }
            }

            winit::event::WindowEvent::MouseWheel { delta, phase, .. } => {
                let position = window.0.state.mouse_position.get();
                let modifiers = self.current_modifiers;

                let scroll_delta = match delta {
                    winit::event::MouseScrollDelta::LineDelta(x, y) => {
                        crate::ScrollDelta::Lines(point(x, y))
                    }
                    winit::event::MouseScrollDelta::PixelDelta(delta) => {
                        let scale_factor = window.scale_factor();
                        crate::ScrollDelta::Pixels(point(
                            Pixels(delta.x as f32 / scale_factor),
                            Pixels(delta.y as f32 / scale_factor),
                        ))
                    }
                };

                let touch_phase = match phase {
                    winit::event::TouchPhase::Started => crate::TouchPhase::Started,
                    winit::event::TouchPhase::Moved => crate::TouchPhase::Moved,
                    winit::event::TouchPhase::Ended | winit::event::TouchPhase::Cancelled => {
                        crate::TouchPhase::Ended
                    }
                };

                let platform_event = PlatformInput::ScrollWheel(ScrollWheelEvent {
                    position,
                    delta: scroll_delta,
                    modifiers,
                    touch_phase,
                });

                window
                    .0
                    .state
                    .callbacks
                    .invoke_mut(&window.0.state.callbacks.on_input, |cb| {
                        cb(platform_event.clone());
                    });
            }

            winit::event::WindowEvent::Ime(ime) => {
                handle_ime_event(&window, &ime);
            }

            _ => (),
        }

        self.clear_active_context();
    }
}

const DOUBLE_CLICK_THRESHOLD_MS: u128 = 500;
const DOUBLE_CLICK_DISTANCE: f32 = 5.0;

/// How often a window that keeps wanting frames is asked to redraw. 250 Hz is
/// above the refresh rate of nearly every display, so no window waits for a
/// frame it could show.
const FRAME_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(4);
/// How long the event loop sleeps when nothing happens. Another thread losing
/// the GPU device sends no event, so `recover_lost_device` has to look.
const IDLE_WAKE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// How often a replacement for a lost GPU device is tried.
#[cfg(not(target_family = "wasm"))]
const DEVICE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

impl ClickState {
    fn update(
        &mut self,
        button: MouseButton,
        position: crate::Point<Pixels>,
        now: Instant,
    ) -> usize {
        let is_same_button = self.last_button == button;
        let is_within_time = self
            .last_time
            .map(|t| now.duration_since(t).as_millis() < DOUBLE_CLICK_THRESHOLD_MS)
            .unwrap_or(false);
        let distance = ((position.x - self.last_position.x).0.powi(2)
            + (position.y - self.last_position.y).0.powi(2))
        .sqrt();
        let is_within_distance = distance < DOUBLE_CLICK_DISTANCE;

        if is_same_button && is_within_time && is_within_distance {
            self.current_count += 1;
        } else {
            self.current_count = 1;
        }

        self.last_button = button;
        self.last_position = position;
        self.last_time = Some(now);

        self.current_count
    }
}

fn winit_modifiers_to_gpui(modifiers: winit::keyboard::ModifiersState) -> Modifiers {
    Modifiers {
        control: modifiers.control_key(),
        alt: modifiers.alt_key(),
        shift: modifiers.shift_key(),
        platform: modifiers.super_key(),
        function: false,
    }
}

fn winit_mouse_button_to_gpui(button: winit::event::MouseButton) -> MouseButton {
    match button {
        winit::event::MouseButton::Left => MouseButton::Left,
        winit::event::MouseButton::Right => MouseButton::Right,
        winit::event::MouseButton::Middle => MouseButton::Middle,
        winit::event::MouseButton::Back => MouseButton::Navigate(crate::NavigationDirection::Back),
        winit::event::MouseButton::Forward => {
            MouseButton::Navigate(crate::NavigationDirection::Forward)
        }
        winit::event::MouseButton::Other(_) => MouseButton::Left,
    }
}

/// Convert a byte offset into a UTF-8 string into the equivalent offset in
/// UTF-16 code units. winit's IME preedit cursor is byte-wise indexed, whereas
/// GPUI's input handler API uses UTF-16 ranges (matching macOS' text input
/// contracts), so we translate here.
fn byte_to_utf16_offset(text: &str, byte_offset: usize) -> usize {
    let byte_offset = byte_offset.min(text.len());
    let mut utf16 = 0;
    for (index, character) in text.char_indices() {
        if index >= byte_offset {
            break;
        }
        utf16 += character.len_utf16();
    }
    utf16
}

/// Forward a winit `Ime` event to the window's platform input handler, bridging
/// winit's IME protocol onto GPUI's `InputHandler` (the `NSTextInputClient`-style
/// API). Without this, IME composition/commit text never reaches the editor and
/// the candidate window is never positioned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextInputBackend {
    Wayland,
    X11,
    Other,
}

fn text_input_backend(window: &CrossWindow) -> TextInputBackend {
    #[cfg(target_os = "linux")]
    {
        use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

        return match window
            .window()
            .display_handle()
            .map(|handle| handle.as_raw())
        {
            Ok(RawDisplayHandle::Wayland(_)) => TextInputBackend::Wayland,
            Ok(RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_)) => TextInputBackend::X11,
            _ => TextInputBackend::Other,
        };
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        TextInputBackend::Other
    }
}

fn accepts_ime_commit_without_preedit(window: &CrossWindow) -> bool {
    matches!(
        text_input_backend(window),
        TextInputBackend::Wayland | TextInputBackend::X11
    )
}

fn handle_ime_event(window: &CrossWindow, ime: &winit::event::Ime) {
    let mut handler = window.0.state.input_handler.borrow_mut();
    let Some(input_handler) = handler.as_mut() else {
        // No focused text input to route IME state to; nothing to do.
        return;
    };

    match ime {
        winit::event::Ime::Enabled => {
            input_handler.update_ime_cursor();
        }
        winit::event::Ime::Preedit(text, cursor) => {
            let selected_range = cursor.map(|(start, end)| {
                byte_to_utf16_offset(text, start)..byte_to_utf16_offset(text, end)
            });
            input_handler.replace_and_mark_text_in_range(None, text, selected_range);
            input_handler.update_ime_cursor();
            let composition = window.0.state.ime_composition.get();
            window.0.state.ime_composition.set(if text.is_empty() {
                if composition != ImeCompositionState::Idle {
                    ImeCompositionState::ClearedForCommit
                } else {
                    ImeCompositionState::Idle
                }
            } else {
                ImeCompositionState::Composing
            });
        }
        winit::event::Ime::Commit(text) => {
            let had_preedit = window.0.state.ime_composition.get() != ImeCompositionState::Idle;
            window
                .0
                .state
                .ime_composition
                .set(ImeCompositionState::Idle);

            // X11 chooses either a key event or an IME commit while composing;
            // Wayland's text-input protocol is the sole text source on that
            // backend. Windows and macOS commits are accepted only when an IME
            // preedit established an active composition.
            if !had_preedit && !accepts_ime_commit_without_preedit(window) {
                return;
            }
            input_handler.commit_text(text);
            input_handler.update_ime_cursor();
        }
        winit::event::Ime::Disabled => {
            window
                .0
                .state
                .ime_composition
                .set(ImeCompositionState::Idle);
            input_handler.unmark_text();
        }
    }
}

#[derive(Debug)]
pub(crate) struct CrossDisplay {
    id: crate::DisplayId,
    uuid: uuid::Uuid,
    bounds: crate::Bounds<Pixels>,
    refresh_rate_millihertz: Option<u32>,
}

impl CrossDisplay {
    pub(crate) fn from_monitor(monitor: &winit::monitor::MonitorHandle) -> Self {
        let fingerprint = monitor_fingerprint(monitor);

        Self {
            id: stable_display_id(&fingerprint, &mut HashSet::new()),
            uuid: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &fingerprint),
            bounds: Self::display_bounds(monitor),
            refresh_rate_millihertz: monitor.refresh_rate_millihertz(),
        }
    }

    fn display_bounds(monitor: &winit::monitor::MonitorHandle) -> crate::Bounds<Pixels> {
        let scale_factor = monitor.scale_factor() as f32;
        let position = monitor.position();
        let size = monitor.size();
        crate::Bounds::new(
            point(
                Pixels(position.x as f32 / scale_factor),
                Pixels(position.y as f32 / scale_factor),
            ),
            crate::Size {
                width: Pixels(size.width as f32 / scale_factor),
                height: Pixels(size.height as f32 / scale_factor),
            },
        )
    }
}

impl crate::PlatformDisplay for CrossDisplay {
    fn id(&self) -> crate::DisplayId {
        self.id
    }

    fn uuid(&self) -> anyhow::Result<uuid::Uuid> {
        Ok(self.uuid)
    }

    fn bounds(&self) -> crate::Bounds<Pixels> {
        self.bounds
    }

    fn refresh_rate_millihertz(&self) -> Option<u32> {
        self.refresh_rate_millihertz
    }
}

fn collect_displays(
    event_loop: &ActiveEventLoop,
) -> (
    Vec<Rc<dyn crate::PlatformDisplay>>,
    Option<crate::DisplayId>,
) {
    let primary_fingerprint = event_loop
        .primary_monitor()
        .as_ref()
        .map(monitor_fingerprint);

    let mut primary_display_id = None;
    let mut used_display_ids = HashSet::new();
    let displays = event_loop
        .available_monitors()
        .map(|monitor| {
            let fingerprint = monitor_fingerprint(&monitor);
            let display_id = stable_display_id(&fingerprint, &mut used_display_ids);
            if Some(fingerprint.clone()) == primary_fingerprint {
                primary_display_id = Some(display_id);
            }

            Rc::new(CrossDisplay {
                id: display_id,
                uuid: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &fingerprint),
                bounds: CrossDisplay::display_bounds(&monitor),
                refresh_rate_millihertz: monitor.refresh_rate_millihertz(),
            }) as Rc<dyn crate::PlatformDisplay>
        })
        .collect::<Vec<_>>();

    (displays, primary_display_id)
}

fn monitor_fingerprint(monitor: &winit::monitor::MonitorHandle) -> Vec<u8> {
    let mut fingerprint = Vec::new();
    if let Some(name) = monitor.name() {
        fingerprint.extend_from_slice(name.as_bytes());
    }

    let position = monitor.position();
    fingerprint.extend_from_slice(&position.x.to_le_bytes());
    fingerprint.extend_from_slice(&position.y.to_le_bytes());

    let size = monitor.size();
    fingerprint.extend_from_slice(&size.width.to_le_bytes());
    fingerprint.extend_from_slice(&size.height.to_le_bytes());

    fingerprint.extend_from_slice(&monitor.scale_factor().to_bits().to_le_bytes());
    fingerprint
}

fn stable_display_id(fingerprint: &[u8], used_ids: &mut HashSet<u32>) -> crate::DisplayId {
    let base = (seahash::hash(fingerprint) as u32).max(1);
    let mut candidate = base;

    while !used_ids.insert(candidate) {
        candidate = candidate.wrapping_add(1);
        if candidate == 0 {
            candidate = 1;
        }
    }

    crate::DisplayId(candidate)
}

#[cfg(target_os = "macos")]
fn activate_native_app(ignoring_other_apps: bool) {
    use objc2_app_kit::NSApp;
    use objc2_foundation::MainThreadMarker;

    let Some(mtm) = MainThreadMarker::new() else {
        log::warn!("activate called off main thread; skipping native activation");
        return;
    };

    let app = NSApp(mtm);
    if ignoring_other_apps {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    } else {
        unsafe { app.activate() };
    }
}

#[cfg(not(target_os = "macos"))]
fn activate_native_app(_ignoring_other_apps: bool) {}

#[cfg(target_os = "macos")]
fn hide_native_app() {
    use objc2_app_kit::NSApp;
    use objc2_foundation::MainThreadMarker;

    let Some(mtm) = MainThreadMarker::new() else {
        log::warn!("hide called off main thread; skipping native hide");
        return;
    };

    let app = NSApp(mtm);
    app.hide(None);
}

#[cfg(not(target_os = "macos"))]
fn hide_native_app() {}

#[cfg(target_os = "macos")]
fn hide_other_native_apps() {
    use objc2_app_kit::NSApp;
    use objc2_foundation::MainThreadMarker;

    let Some(mtm) = MainThreadMarker::new() else {
        log::warn!("hide_other_apps called off main thread; skipping native hide-other-apps");
        return;
    };

    let app = NSApp(mtm);
    app.hideOtherApplications(None);
}

#[cfg(not(target_os = "macos"))]
fn hide_other_native_apps() {
    log::debug!("hide_other_apps has no native equivalent on this platform");
}

#[cfg(target_os = "macos")]
fn unhide_other_native_apps() {
    use objc2_app_kit::NSApp;
    use objc2_foundation::MainThreadMarker;

    let Some(mtm) = MainThreadMarker::new() else {
        log::warn!("unhide_other_apps called off main thread; skipping native unhide-all-apps");
        return;
    };

    let app = NSApp(mtm);
    unsafe { app.unhideAllApplications(None) };
}

#[cfg(not(target_os = "macos"))]
fn unhide_other_native_apps() {
    log::debug!("unhide_other_apps has no native equivalent on this platform");
}

fn find_action_at_index<'a>(
    items: &'a [crate::OwnedMenuItem],
    index: &mut usize,
) -> Option<&'a dyn crate::Action> {
    for item in items {
        match item {
            crate::OwnedMenuItem::Action { action, .. } => {
                if *index == 0 {
                    return Some(action.as_ref());
                }
                *index -= 1;
            }
            crate::OwnedMenuItem::Submenu(submenu) => {
                if let Some(action) = find_action_at_index(&submenu.items, index) {
                    return Some(action);
                }
            }
            crate::OwnedMenuItem::Separator | crate::OwnedMenuItem::SystemMenu(_) => {}
        }
    }

    None
}

/// Note a physical modifier key going down or up. Returns whether that changed
/// which keys are down; other keys change nothing.
fn set_modifier_side(
    sides: &mut ModifierSides,
    key: winit::keyboard::PhysicalKey,
    down: bool,
) -> bool {
    use winit::keyboard::{KeyCode, PhysicalKey};

    let PhysicalKey::Code(code) = key else {
        return false;
    };
    let held = match code {
        KeyCode::ShiftLeft => &mut sides.left.shift,
        KeyCode::ShiftRight => &mut sides.right.shift,
        KeyCode::ControlLeft => &mut sides.left.control,
        KeyCode::ControlRight => &mut sides.right.control,
        KeyCode::AltLeft => &mut sides.left.alt,
        KeyCode::AltRight => &mut sides.right.alt,
        KeyCode::SuperLeft => &mut sides.left.platform,
        KeyCode::SuperRight => &mut sides.right.platform,
        _ => return false,
    };
    std::mem::replace(held, down) != down
}

fn winit_key_to_keystroke(
    logical_key: &winit::keyboard::Key,
    modifiers: Modifiers,
    text_with_all_modifiers: Option<&str>,
) -> Option<Keystroke> {
    use winit::keyboard::Key as WKey;
    use winit::keyboard::NamedKey;

    // Winit's ordinary text can be the logical letter on Ctrl and Command
    // shortcuts. Use the native payload so AltGr and composed text still work.
    let text = text_with_all_modifiers.filter(|text| {
        !modifiers.platform && !text.is_empty() && !text.chars().any(char::is_control)
    });
    let unmodified_text =
        !modifiers.control && !modifiers.platform && !modifiers.function && !modifiers.alt;

    let (key, key_char) = match logical_key {
        WKey::Named(named) => {
            let key_name = match named {
                NamedKey::Backspace => "backspace",
                NamedKey::Tab => "tab",
                NamedKey::Enter => "enter",
                NamedKey::Escape => "escape",
                NamedKey::Space => "space",
                NamedKey::ArrowLeft => "left",
                NamedKey::ArrowRight => "right",
                NamedKey::ArrowUp => "up",
                NamedKey::ArrowDown => "down",
                NamedKey::Home => "home",
                NamedKey::End => "end",
                NamedKey::PageUp => "pageup",
                NamedKey::PageDown => "pagedown",
                NamedKey::Insert => "insert",
                NamedKey::Delete => "delete",
                NamedKey::F1 => "f1",
                NamedKey::F2 => "f2",
                NamedKey::F3 => "f3",
                NamedKey::F4 => "f4",
                NamedKey::F5 => "f5",
                NamedKey::F6 => "f6",
                NamedKey::F7 => "f7",
                NamedKey::F8 => "f8",
                NamedKey::F9 => "f9",
                NamedKey::F10 => "f10",
                NamedKey::F11 => "f11",
                NamedKey::F12 => "f12",
                NamedKey::BrowserBack => "back",
                NamedKey::BrowserForward => "forward",
                // Modifier-only keys don't produce keystrokes by themselves
                NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::Super
                | NamedKey::Meta => return None,
                _ => return None,
            };
            let key_char = match named {
                NamedKey::Space => text.or_else(|| unmodified_text.then_some(" ")),
                _ => None,
            };
            (key_name.to_string(), key_char.map(str::to_owned))
        }
        WKey::Character(character) => {
            let key = character.to_lowercase();
            let key_char = text.map(str::to_owned).or_else(|| {
                (unmodified_text && text_with_all_modifiers.is_none()).then(|| {
                    if modifiers.shift {
                        character.to_uppercase()
                    } else {
                        character.to_string()
                    }
                })
            });
            (key, key_char)
        }
        WKey::Unidentified(_) => {
            let text = text?;
            (text.to_lowercase(), Some(text.to_owned()))
        }
        WKey::Dead(_) => return None,
    };

    Some(Keystroke {
        modifiers,
        key,
        key_char,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        clipboard_item_from_contents, set_modifier_side, system_clipboard_contents,
        winit_key_to_keystroke,
    };
    use crate::{ClipboardEntry, ClipboardFormat, ClipboardItem, ModifierSides, Modifiers};
    use clipboard_rs::ClipboardContent;
    use winit::keyboard::{Key, NamedKey};

    #[test]
    fn a_modifier_key_is_noted_on_its_own_side() {
        use winit::keyboard::{KeyCode, PhysicalKey};

        let mut sides = ModifierSides::default();
        let right_shift = PhysicalKey::Code(KeyCode::ShiftRight);
        assert!(set_modifier_side(&mut sides, right_shift, true));
        assert!(sides.right.shift && !sides.left.shift);
        // A repeat changes nothing, and neither does a key that is no modifier.
        assert!(!set_modifier_side(&mut sides, right_shift, true));
        assert!(!set_modifier_side(
            &mut sides,
            PhysicalKey::Code(KeyCode::KeyW),
            true
        ));
        assert!(set_modifier_side(&mut sides, right_shift, false));
        assert_eq!(sides, ModifierSides::default());
    }

    #[test]
    fn translates_space_to_text_input() {
        let keystroke =
            winit_key_to_keystroke(&Key::Named(NamedKey::Space), Modifiers::default(), None)
                .expect("space should produce a keystroke");

        assert_eq!(keystroke.key, "space");
        assert_eq!(keystroke.key_char.as_deref(), Some(" "));
    }

    #[test]
    fn does_not_treat_command_space_as_text_input() {
        let keystroke = winit_key_to_keystroke(
            &Key::Named(NamedKey::Space),
            Modifiers {
                platform: true,
                ..Modifiers::default()
            },
            Some(" "),
        )
        .expect("command-space should still produce a keystroke");

        assert_eq!(keystroke.key, "space");
        assert_eq!(keystroke.key_char, None);
    }

    #[test]
    fn only_native_text_is_available_from_modified_keys() {
        for (modifiers, native_text, expected) in [
            (
                Modifiers {
                    platform: true,
                    ..Default::default()
                },
                "k",
                None,
            ),
            (
                Modifiers {
                    control: true,
                    ..Default::default()
                },
                "\u{b}",
                None,
            ),
            (
                Modifiers {
                    control: true,
                    alt: true,
                    ..Default::default()
                },
                "€",
                Some("€"),
            ),
            (
                Modifiers {
                    shift: true,
                    ..Default::default()
                },
                "K",
                Some("K"),
            ),
            (Modifiers::default(), "é", Some("é")),
        ] {
            let keystroke =
                winit_key_to_keystroke(&Key::Character("k".into()), modifiers, Some(native_text))
                    .expect("the logical key remains available for matching");
            assert_eq!(keystroke.key, "k");
            assert_eq!(keystroke.key_char.as_deref(), expected);
        }
    }

    const TEST_FORMAT: ClipboardFormat = ClipboardFormat {
        mime_type: "application/x-gpui-test-data",
        macos_uti: "dev.gpui.test-data",
    };
    const OTHER_FORMAT: ClipboardFormat = ClipboardFormat {
        mime_type: "application/x-gpui-test-other",
        macos_uti: "dev.gpui.test-other",
    };

    #[test]
    fn custom_formats_roundtrip_with_text_and_binary_data() {
        let original = ClipboardItem::new_string("clipboard text".to_owned())
            .with_custom(TEST_FORMAT, vec![0, 255, 128, 0])
            .with_custom(OTHER_FORMAT, Vec::new());
        let contents = system_clipboard_contents(&original).expect("item should be supported");
        assert!(contents.iter().any(|content| matches!(content,
            ClipboardContent::Other(name, data)
                if name == TEST_FORMAT.native_name() && data == &[0, 255, 128, 0]
        )));
        let restored = clipboard_item_from_contents(contents, &[TEST_FORMAT, OTHER_FORMAT])
            .expect("item should be readable");
        assert_eq!(restored, original);
    }

    #[test]
    fn custom_data_roundtrips_without_text() {
        let original = ClipboardItem::from(ClipboardEntry::Custom {
            format: TEST_FORMAT,
            data: vec![0, 255],
        });
        let contents =
            system_clipboard_contents(&original).expect("custom data should be supported");
        let restored = clipboard_item_from_contents(contents, &[TEST_FORMAT])
            .expect("custom data should be readable without text");
        assert_eq!(restored, original);
        assert!(restored.text().is_none());
    }

    #[test]
    fn only_requested_custom_formats_are_read() {
        let original = ClipboardItem::new_string("clipboard text".to_owned())
            .with_custom(TEST_FORMAT, vec![1])
            .with_custom(OTHER_FORMAT, vec![2]);
        let contents = system_clipboard_contents(&original).expect("item should be supported");
        let restored = clipboard_item_from_contents(contents, &[OTHER_FORMAT])
            .expect("text and requested format should be readable");
        assert_eq!(restored.text().as_deref(), Some("clipboard text"));
        assert!(restored.custom(TEST_FORMAT).is_none());
        assert_eq!(restored.custom(OTHER_FORMAT), Some([2].as_slice()));
        assert!(
            clipboard_item_from_contents(
                vec![ClipboardContent::Other(
                    "application/x-unknown".to_owned(),
                    vec![1]
                )],
                &[TEST_FORMAT],
            )
            .is_none()
        );
    }

    #[test]
    fn replacing_custom_data_preserves_other_representations() {
        let item = ClipboardItem::new_string("clipboard text".to_owned())
            .with_custom(TEST_FORMAT, vec![1])
            .with_custom(OTHER_FORMAT, vec![2])
            .with_custom(TEST_FORMAT, vec![3]);
        assert_eq!(item.entries().len(), 3);
        assert_eq!(item.custom(TEST_FORMAT), Some([3].as_slice()));
        assert_eq!(item.custom(OTHER_FORMAT), Some([2].as_slice()));
        assert_eq!(item.text().as_deref(), Some("clipboard text"));
    }

    #[test]
    fn plain_clipboard_text_does_not_offer_custom_formats() {
        let item = ClipboardItem::new_string("plain".to_owned());
        let contents = system_clipboard_contents(&item).expect("text item should be supported");
        let restored = clipboard_item_from_contents(contents, &[TEST_FORMAT])
            .expect("text should still be readable when a custom format is unavailable");
        assert_eq!(restored, item);
        assert!(restored.custom(TEST_FORMAT).is_none());
    }

    #[gpui::test]
    fn custom_formats_are_requested_through_app_context(cx: &mut crate::TestAppContext) {
        let item = ClipboardItem::new_string("clipboard text".to_owned())
            .with_custom(TEST_FORMAT, vec![0, 255])
            .with_custom(OTHER_FORMAT, vec![1]);
        cx.update(|cx| {
            cx.write_to_clipboard(item.clone());
            let plain = cx.read_from_clipboard().expect("text should be readable");
            assert_eq!(plain.text().as_deref(), Some("clipboard text"));
            assert!(plain.custom(TEST_FORMAT).is_none());
            let custom = cx
                .read_from_clipboard_with_formats(&[TEST_FORMAT])
                .expect("custom data should be readable");
            assert_eq!(custom.custom(TEST_FORMAT), Some([0, 255].as_slice()));
            assert!(custom.custom(OTHER_FORMAT).is_none());
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn custom_data_roundtrips_through_macos_pasteboard() {
        use objc2::{rc::autoreleasepool, runtime::ProtocolObject};
        use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString};
        use objc2_foundation::{NSArray, NSData, NSString};

        autoreleasepool(|_| unsafe {
            // A private pasteboard leaves the user's general clipboard untouched.
            let pasteboard = NSPasteboard::pasteboardWithUniqueName();
            let pasteboard_item = NSPasteboardItem::new();
            let original = ClipboardItem::new_string("clipboard text".to_owned())
                .with_custom(TEST_FORMAT, vec![0, 255, 128, 0]);
            let contents = system_clipboard_contents(&original).expect("item should be supported");
            for content in contents {
                let written = match content {
                    ClipboardContent::Text(text) => pasteboard_item
                        .setString_forType(&NSString::from_str(&text), NSPasteboardTypeString),
                    ClipboardContent::Other(format, data) => pasteboard_item
                        .setData_forType(&NSData::with_bytes(&data), &NSString::from_str(&format)),
                    _ => panic!("unexpected clipboard representation"),
                };
                assert!(written, "pasteboard representation should be accepted");
            }
            let objects = NSArray::from_vec(vec![ProtocolObject::from_retained(pasteboard_item)]);
            assert!(pasteboard.writeObjects(&objects));

            let text = pasteboard
                .stringForType(NSPasteboardTypeString)
                .expect("pasteboard text should be readable");
            let data = pasteboard
                .dataForType(&NSString::from_str(TEST_FORMAT.macos_uti))
                .expect("pasteboard custom data should be readable");
            let restored = clipboard_item_from_contents(
                vec![
                    ClipboardContent::Text(text.to_string()),
                    ClipboardContent::Other(
                        TEST_FORMAT.macos_uti.to_owned(),
                        data.bytes().to_vec(),
                    ),
                ],
                &[TEST_FORMAT],
            )
            .expect("item should be readable");
            assert_eq!(restored, original);
        });
    }
}

/// Set the macOS application Dock icon by calling `NSApp setApplicationIconImage:`.
///
/// `winit`'s `with_window_icon` only sets the per-window miniaturised thumbnail
/// (shown in the Dock when *that specific window* is minimised). To change the
/// live Dock tile for the running process — which is what users see as the "app
/// icon" — we must call `[NSApp setApplicationIconImage:]` directly.
///
/// This is a no-op on all other platforms (the cfg gate in the call site ensures
/// this function is never compiled in non-macOS builds).
#[cfg(target_os = "macos")]
fn set_macos_dock_icon(icon: &crate::WindowIcon) {
    use image::{ImageBuffer, Rgba, imageops};
    use objc2::ClassType;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{MainThreadMarker, NSData};

    // macOS Dock icons are capped at 512×512 (1024×1024 @2×).
    // If we hand NSImage a larger image it reports a bigger "natural size"
    // and the Dock renders the tile bigger than every other app icon.
    const MAX_DOCK_ICON_PX: u32 = 512;

    let Some(buf) =
        ImageBuffer::<Rgba<u8>, _>::from_raw(icon.width, icon.height, icon.rgba.clone())
    else {
        log::warn!("set_macos_dock_icon: icon dimensions don't match pixel buffer");
        return;
    };

    // Downscale only if the image is larger than the Dock cap.
    let buf = if icon.width > MAX_DOCK_ICON_PX || icon.height > MAX_DOCK_ICON_PX {
        imageops::resize(
            &buf,
            MAX_DOCK_ICON_PX,
            MAX_DOCK_ICON_PX,
            imageops::FilterType::Lanczos3,
        )
    } else {
        buf
    };

    let mut png: Vec<u8> = Vec::new();
    if buf
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .is_err()
    {
        log::warn!("set_macos_dock_icon: failed to encode icon as PNG");
        return;
    }

    // SAFETY: `open_window` (our only call site) is always invoked on the main
    // thread, which is the only thread on which AppKit objects may be used.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    unsafe {
        let data = NSData::with_bytes(&png);
        if let Some(ns_image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            app.setApplicationIconImage(Some(&ns_image));
        } else {
            log::warn!("set_macos_dock_icon: NSImage could not decode PNG data");
        }
    }
}
