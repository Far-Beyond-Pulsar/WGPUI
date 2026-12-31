#![doc = include_str!("../README.md")]
#![allow(missing_docs)]
#![deny(missing_docs)]
// Compatibility surface includes intentionally minimal public shims.
#![allow(missing_docs)]
#![allow(clippy::type_complexity)] // Not useful, GPUI makes heavy use of callbacks
#![allow(clippy::collapsible_else_if)] // False positives in platform specific code
#![allow(unused_mut)] // False positives in platform specific code
#![recursion_limit = "256"] // Send/Sync of the compositor thread's inbox (it carries renderers) goes deep into wgpu

extern crate self as gpui;

/// Frame-stage scope: feeds both the crates.io `profiling` frontend (Tracy) and
/// the embedder span profiler installed via `render_stats::set_scope_hook`.
/// Textually before every `mod`, so all modules below can use it.
macro_rules! wgpui_scope {
    ($name:literal) => {
        profiling::scope!($name);
        let _wgpui_external_scope = $crate::render_stats::external_scope($name);
    };
}

/// Scope with a runtime-built name (`format!`-style expression). The expression
/// is evaluated only while the embedder profiler is recording.
macro_rules! wgpui_scope_dyn {
    ($name:expr) => {
        let _wgpui_external_scope = $crate::render_stats::external_scope_with(|| $name);
    };
}

#[macro_use]
mod action;
mod app;

mod arena;
mod asset_cache;
mod assets;
mod bounds_tree;
mod color;
/// The default colors used by GPUI.
pub mod default_colors;
mod element;
mod elements;
mod executor;
#[cfg(feature = "flamegraph")]
mod flamegraph;
#[cfg(feature = "flamegraph")]
mod flamegraph_gpu;
#[cfg(feature = "flamegraph")]
mod flamegraph_ui_capture;
#[cfg(feature = "flamegraph")]
mod flamegraph_replay;
mod geometry;
mod gestures;
mod accessibility;
mod debug_compat;
mod global;
mod input;
mod inspector;
mod instance;
mod interactive;
mod occlusion;
mod key_dispatch;
mod keymap;
mod layer;
mod path_builder;
#[cfg(test)]
mod perf_ab_tests;
mod platform;
pub mod prelude;
pub mod present_timing;
pub mod debug_ui_stall;
pub mod compositor_thread;
mod frame_packet;
mod queue;
pub mod render_stats;
pub mod ui_frame_signal;
pub mod ui_work;
mod scene;
mod scene_pack;
mod scroll_gesture;
mod scroll_momentum;
pub mod shared_runtime;
mod shared_string;
mod shared_uri;
mod style;
mod styled;
mod subscription;
#[cfg(not(target_family = "wasm"))]
mod svg_renderer;
mod tab_stop;
mod taffy;
mod texture_export;
#[cfg(any(test, feature = "test-support"))]
pub mod test;
#[cfg(all(any(test, feature = "test-support"), not(target_family = "wasm")))]
pub mod headless;
#[cfg(any(test, feature = "leak-detection"))]
mod test_mode;
mod text_system;
mod time_ext;
mod util;
mod view;
mod window;

#[cfg(doc)]
pub mod _ownership_and_data_flow;

/// Do not touch, here be dragons for use by gpui_macros and such.
#[doc(hidden)]
pub mod private {
    pub use anyhow;
    pub use inventory;
    pub use schemars;
    pub use serde;
    pub use serde_json;
}

mod seal {
    /// A mechanism for restricting implementations of a trait to only those in GPUI.
    /// See: <https://predr.ag/blog/definitive-guide-to-sealed-traits-in-rust/>
    pub trait Sealed {}
}

pub use action::*;
pub use anyhow::Result;
pub use app::*;
pub(crate) use arena::*;
// `Arena` itself (only `Arena` — `ArenaBox` etc. stay crate-internal) is
// public because `ElementArenaScope::enter` takes `&RefCell<Arena>`.
pub use arena::Arena;
pub use asset_cache::*;
pub use assets::*;
pub use color::*;
pub use ctor::ctor;
pub use default_colors::*;
pub use element::*;
pub use elements::*;
pub use executor::*;
pub use geometry::*;
pub use gestures::*;
pub use accessibility::*;
pub use debug_compat::*;
pub use global::*;
pub use gpui_macros::{AppContext, IntoElement, Render, VisualContext, register_action, test};
#[cfg(not(target_family = "wasm"))]
pub use http_client;
pub use input::*;
pub use inspector::*;
pub use interactive::*;

/// Minimal spring primitives shared by motion components.
#[derive(Clone, Copy, Debug)]
pub struct SpringState { pub position: f32, pub velocity: f32 }
#[derive(Clone, Copy, Debug)]
pub struct SpringConfig { stiffness: f32, damping: f32, mass: f32 }
impl SpringConfig {
    pub const fn new(stiffness: f32, damping: f32, mass: f32) -> Self { Self { stiffness, damping, mass } }
    pub fn step(self, state: SpringState, target: f32, dt: f32) -> SpringState {
        let acceleration = (self.stiffness * (target - state.position) - self.damping * state.velocity) / self.mass;
        let velocity = state.velocity + acceleration * dt;
        SpringState { position: state.position + velocity * dt, velocity }
    }
    pub fn is_settled(self, state: SpringState, target: f32, epsilon: f32) -> bool {
        (state.position - target).abs() <= epsilon && state.velocity.abs() <= epsilon
    }
}
pub trait SpringTarget { type Output; fn target(&self) -> f32; fn resolve(&self, value: f32) -> Self::Output; }
impl SpringTarget for f32 { type Output = f32; fn target(&self) -> f32 { *self } fn resolve(&self, value: f32) -> f32 { value } }
use key_dispatch::*;
pub use keymap::*;
pub use instance::{InstanceKey, ReconcileKey};
pub use layer::{LayerId, LayerKey, LayerPolicy, LayerTransform};
pub use texture_export::{ExportedTexture, TextureExport};
pub use path_builder::*;
pub use platform::*;
pub use platform::cross::render_context::{WgpuDeviceFactory, WgpuGpuFactory, WgpuOptions};
pub use platform::cross::renderer::{text_coverage_correction, TextCoverageCorrection};
#[cfg(feature = "flamegraph")]
pub use flamegraph::*;
#[cfg(feature = "flamegraph")]
pub use flamegraph_ui_capture::*;
#[cfg(feature = "flamegraph")]
pub use flamegraph_replay::*;
pub(crate) use queue::{PriorityQueueReceiver, PriorityQueueSender};
pub use refineable::*;
pub use scene::*;
pub use shared_string::*;
pub use shared_uri::*;
#[cfg(not(target_family = "wasm"))]
#[cfg(not(target_family = "wasm"))]
pub use smol::Timer;
#[cfg(target_family = "wasm")]
pub use wasm_bindgen_futures::JsFuture as Timer;
use std::{any::Any, future::Future};
pub use style::*;
pub use styled::*;
pub use subscription::*;
#[cfg(not(target_family = "wasm"))]
pub use svg_renderer::*;
#[cfg(target_family = "wasm")]
pub use wasm_svg_stubs::*;
#[cfg(target_family = "wasm")]
#[allow(missing_docs)]
mod wasm_svg_stubs {
    use crate::{DevicePixels, SharedString, Size};
    use std::sync::Arc;

    pub const SMOOTH_SVG_SCALE_FACTOR: f32 = 2.;

    #[derive(Clone, PartialEq, Hash, Eq)]
    pub struct RenderSvgParams {
        pub path: SharedString,
        pub size: Size<DevicePixels>,
    }

    #[derive(Clone)]
    pub struct SvgRenderer;

    impl SvgRenderer {
        pub fn new(_asset_source: Arc<dyn crate::AssetSource>) -> Self {
            Self
        }
        pub fn render_single_frame(
            &self,
            _bytes: &[u8],
            _scale_factor: f32,
            _to_brga: bool,
        ) -> crate::Result<Arc<crate::RenderImage>> {
            anyhow::bail!("SVG rendering not available on WASM")
        }
        pub fn render_alpha_mask(
            &self,
            _params: &RenderSvgParams,
            _bytes: Option<&[u8]>,
        ) -> crate::Result<Option<(crate::Size<DevicePixels>, Vec<u8>)>> {
            anyhow::bail!("SVG rendering not available on WASM")
        }
    }
}
pub(crate) use tab_stop::*;
use taffy::TaffyLayoutEngine;
pub use taffy::{AvailableSpace, LayoutId};
#[cfg(any(test, feature = "test-support"))]
pub use test::*;
pub use text_system::*;
#[cfg(all(any(test, feature = "test-support"), not(target_family = "wasm")))]
pub use util::smol_timeout;
pub use util::{FutureExt, Timeout, arc_cow::ArcCow};
pub use view::*;
pub use window::*;

/// The context trait, allows the different contexts in GPUI to be used
/// interchangeably for certain operations.
pub trait AppContext {
    /// Create a new entity in the app context.
    #[expect(
        clippy::wrong_self_convention,
        reason = "`App::new` is an ubiquitous function for creating entities"
    )]
    fn new<T: 'static>(&mut self, build_entity: impl FnOnce(&mut Context<T>) -> T) -> Entity<T>;

    /// Reserve a slot for a entity to be inserted later.
    /// The returned [Reservation] allows you to obtain the [EntityId] for the future entity.
    fn reserve_entity<T: 'static>(&mut self) -> Reservation<T>;

    /// Insert a new entity in the app context based on a [Reservation] previously obtained from [`reserve_entity`].
    ///
    /// [`reserve_entity`]: Self::reserve_entity
    fn insert_entity<T: 'static>(
        &mut self,
        reservation: Reservation<T>,
        build_entity: impl FnOnce(&mut Context<T>) -> T,
    ) -> Entity<T>;

    /// Update a entity in the app context.
    fn update_entity<T, R>(
        &mut self,
        handle: &Entity<T>,
        update: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R
    where
        T: 'static;

    /// Update a entity in the app context.
    fn as_mut<'a, T>(&'a mut self, handle: &Entity<T>) -> GpuiBorrow<'a, T>
    where
        T: 'static;

    /// Read a entity from the app context.
    fn read_entity<T, R>(&self, handle: &Entity<T>, read: impl FnOnce(&T, &App) -> R) -> R
    where
        T: 'static;

    /// Update a window for the given handle.
    fn update_window<T, F>(&mut self, window: AnyWindowHandle, f: F) -> Result<T>
    where
        F: FnOnce(AnyView, &mut Window, &mut App) -> T;

    /// Run `f` against the entity's *current* window — the most recently
    /// rendered window that referenced the entity. Returns `None` if the
    /// entity has no current window or that window is unavailable. See
    /// [`App::with_window`] for the underlying lookup.
    fn with_window<R>(
        &mut self,
        entity_id: EntityId,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R>;

    /// Read a window off of the application context.
    fn read_window<T, R>(
        &self,
        window: &WindowHandle<T>,
        read: impl FnOnce(Entity<T>, &App) -> R,
    ) -> Result<R>
    where
        T: 'static;

    /// Spawn a future on a background thread
    fn background_spawn<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static;

    /// Read a global from this app context
    fn read_global<G, R>(&self, callback: impl FnOnce(&G, &App) -> R) -> R
    where
        G: Global;
}

/// Returned by [Context::reserve_entity] to later be passed to [Context::insert_entity].
/// Allows you to obtain the [EntityId] for a entity before it is created.
pub struct Reservation<T>(pub(crate) Slot<T>);

impl<T: 'static> Reservation<T> {
    /// Returns the [EntityId] that will be associated with the entity once it is inserted.
    pub fn entity_id(&self) -> EntityId {
        self.0.entity_id()
    }
}

/// This trait is used for the different visual contexts in GPUI that
/// require a window to be present.
pub trait VisualContext: AppContext {
    /// The result type for window operations.
    type Result<T>;

    /// Returns the handle of the window associated with this context.
    fn window_handle(&self) -> AnyWindowHandle;

    /// Update a view with the given callback
    fn update_window_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        update: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> Self::Result<R>;

    /// Create a new entity, with access to `Window`.
    fn new_window_entity<T: 'static>(
        &mut self,
        build_entity: impl FnOnce(&mut Window, &mut Context<T>) -> T,
    ) -> Self::Result<Entity<T>>;

    /// Replace the root view of a window with a new view.
    fn replace_root_view<V>(
        &mut self,
        build_view: impl FnOnce(&mut Window, &mut Context<V>) -> V,
    ) -> Self::Result<Entity<V>>
    where
        V: 'static + Render;

    /// Focus a entity in the window, if it implements the [`Focusable`] trait.
    fn focus<V>(&mut self, entity: &Entity<V>) -> Self::Result<()>
    where
        V: Focusable;
}

/// A trait for tying together the types of a GPUI entity and the events it can
/// emit.
pub trait EventEmitter<E: Any>: 'static {}

/// A helper trait for auto-implementing certain methods on contexts that
/// can be used interchangeably.
pub trait BorrowAppContext {
    /// Set a global value on the context.
    fn set_global<T: Global>(&mut self, global: T);
    /// Updates the global state of the given type.
    fn update_global<G, R>(&mut self, f: impl FnOnce(&mut G, &mut Self) -> R) -> R
    where
        G: Global;
    /// Updates the global state of the given type, creating a default if it didn't exist before.
    fn update_default_global<G, R>(&mut self, f: impl FnOnce(&mut G, &mut Self) -> R) -> R
    where
        G: Global + Default;
}

impl<C> BorrowAppContext for C
where
    C: std::borrow::BorrowMut<App>,
{
    fn set_global<G: Global>(&mut self, global: G) {
        self.borrow_mut().set_global(global)
    }

    #[track_caller]
    fn update_global<G, R>(&mut self, f: impl FnOnce(&mut G, &mut Self) -> R) -> R
    where
        G: Global,
    {
        let mut global = self.borrow_mut().lease_global::<G>();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f(&mut global, self)
        }));
        self.borrow_mut().end_global_lease(global);
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn update_default_global<G, R>(&mut self, f: impl FnOnce(&mut G, &mut Self) -> R) -> R
    where
        G: Global + Default,
    {
        self.borrow_mut().default_global::<G>();
        self.update_global(f)
    }
}

/// A flatten equivalent for anyhow `Result`s.
pub trait Flatten<T> {
    /// Convert this type into a simple `Result<T>`.
    fn flatten(self) -> Result<T>;
}

impl<T> Flatten<T> for Result<Result<T>> {
    fn flatten(self) -> Result<T> {
        self?
    }
}

impl<T> Flatten<T> for Result<T> {
    fn flatten(self) -> Result<T> {
        self
    }
}

/// Information about the GPU GPUI is running on.
#[derive(Default, Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct GpuSpecs {
    /// Whether the GPU is really a fake (like `llvmpipe`) running on the CPU.
    pub is_software_emulated: bool,
    /// The name of the device, as reported by Vulkan.
    pub device_name: String,
    /// The name of the driver, as reported by Vulkan.
    pub driver_name: String,
    /// Further information about the driver, as reported by Vulkan.
    pub driver_info: String,
}
