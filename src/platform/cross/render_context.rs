use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::surface_registry::SurfaceRegistry;

/// Creates a device and queue for the adapter selected by WGPUI.
/// Makes the whole GPU, instance included, for a host whose device something
/// else must take part in creating (an OpenXR runtime). Given the features the
/// window needs; `None` to leave the GPU to the usual path, an error to fall
/// back to it.
pub type WgpuGpuFactory = Arc<
    dyn Fn(
            wgpu::Features,
        ) -> Option<anyhow::Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue)>>
        + Send
        + Sync,
>;

pub type WgpuDeviceFactory = Arc<
    dyn Fn(
            &wgpu::Adapter,
            &wgpu::DeviceDescriptor<'_>,
        ) -> anyhow::Result<(wgpu::Device, wgpu::Queue)>
        + Send
        + Sync,
>;

/// Options for configuring the WGPU backend.
#[derive(Clone)]
pub struct WgpuOptions {
    /// Additional WGPU features to request when creating the device.
    /// These are OR'd with the features WGPUI itself requires.
    pub additional_features: wgpu::Features,
    /// WGPU features enabled when the selected adapter has them; they never
    /// filter adapters.
    pub optional_features: wgpu::Features,

    /// Maximum number of frames the GPU can queue ahead before blocking.
    /// Higher values improve throughput at the cost of input latency.
    pub desired_maximum_frame_latency: u32,
    /// Restrict adapter enumeration to the selected graphics backend.
    pub backends: wgpu::Backends,
    /// Adapter power/performance policy.
    pub power_preference: wgpu::PowerPreference,
    /// Explicit opt-in to wgpu's experimental ray-query feature.
    pub hardware_ray_queries: bool,
    /// Prefer these backends when multiple adapters meet the required features.
    /// Adapters using other backends remain eligible.
    pub preferred_backends: wgpu::Backends,
    /// Customize native device creation, for example to enable video queues.
    /// The factory must satisfy the supplied feature and limit requirements.
    pub device_factory: Option<WgpuDeviceFactory>,
    /// Tried before everything else ([`WgpuGpuFactory`]).
    pub gpu_factory: Option<WgpuGpuFactory>,
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            additional_features: wgpu::Features::empty(),
            optional_features: wgpu::Features::empty(),
            desired_maximum_frame_latency: 2,
            backends: wgpu::Backends::all(),
            power_preference: wgpu::PowerPreference::HighPerformance,
            hardware_ray_queries: false,
            preferred_backends: wgpu::Backends::empty(),
            device_factory: None,
            gpu_factory: None,
        }
    }
}

/// The platform's current GPU context, shared by everything that opens
/// windows. Empty until one is made (headless, or WASM before its async
/// init); replaced when the device is lost.
#[derive(Clone, Default)]
pub(crate) struct ContextSlot(Arc<parking_lot::RwLock<Option<Arc<WgpuContext>>>>);

impl ContextSlot {
    /// A slot with the context `options` ask for, or an empty one and why there
    /// is none.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn open(options: &WgpuOptions) -> (Self, Option<String>) {
        let slot = Self::default();
        let error = match WgpuContext::new(options) {
            Ok(context) => {
                slot.set(Arc::new(context));
                None
            }
            Err(error) => {
                log::error!("There is no GPU to draw with: {error:#}");
                Some(format!("{error:#}"))
            }
        };
        (slot, error)
    }

    pub(crate) fn get(&self) -> Option<Arc<WgpuContext>> {
        self.0.read().clone()
    }

    pub(crate) fn set(&self, context: Arc<WgpuContext>) {
        *self.0.write() = Some(context);
    }
}

/// Why none of the adapters `found` can draw: what each of them lacks.
#[cfg(not(target_family = "wasm"))]
fn no_usable_gpu(
    found: &[(wgpu::AdapterInfo, wgpu::Features)],
    required: wgpu::Features,
) -> anyhow::Error {
    if found.is_empty() {
        return anyhow::anyhow!("no graphics card was found");
    }
    let lacking: Vec<String> = (found.iter())
        .map(|(info, features)| {
            let missing: Vec<_> = (required - *features).iter_names().map(|(name, _)| name).collect();
            let driver = format!("{} {}", info.driver, info.driver_info);
            let problem = if missing.is_empty() {
                "cannot present to the window".to_owned()
            } else {
                format!("lacks {}", missing.join(", "))
            };
            format!(
                "{} ({:?}, driver {}) {problem}",
                info.name,
                info.backend,
                match driver.trim() {
                    "" => "unknown",
                    driver => driver,
                },
            )
        })
        .collect();
    anyhow::anyhow!("{}", lacking.join("; "))
}

/// What the adapter ranking knows about one adapter.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy)]
struct AdapterCandidate {
    backend: wgpu::Backend,
    device_type: wgpu::DeviceType,
    /// Has every required feature.
    capable: bool,
    /// Can present to the window; true while there is no window to ask about.
    presents: bool,
    /// Has the features that are wanted and not required.
    has_optional: bool,
}

/// The adapter to draw with, as an index into `candidates`: one that is
/// capable and presents, on a preferred backend if there is one, then the
/// kind of GPU `power_preference` asks for.
#[cfg(not(target_family = "wasm"))]
fn choose_adapter(
    candidates: &[AdapterCandidate],
    power_preference: wgpu::PowerPreference,
    preferred_backends: wgpu::Backends,
) -> Option<usize> {
    use wgpu::DeviceType::{DiscreteGpu, IntegratedGpu};
    (candidates.iter().enumerate())
        .filter(|(_, candidate)| candidate.capable && candidate.presents)
        .max_by_key(|(_, candidate)| {
            let type_rank = match (power_preference, candidate.device_type) {
                (wgpu::PowerPreference::HighPerformance, DiscreteGpu) => 3,
                (wgpu::PowerPreference::LowPower, IntegratedGpu) => 3,
                (_, DiscreteGpu) => 2,
                (_, IntegratedGpu) => 1,
                _ => 0,
            };
            (
                preferred_backends.contains(wgpu::Backends::from(candidate.backend)),
                type_rank,
                candidate.has_optional,
            )
        })
        .map(|(index, _)| index)
}

pub struct WgpuContext {
    pub(super) adapter: wgpu::Adapter,
    // `pub(crate)`, not `pub(super)` like most of this struct's other
    // fields: Phase 4b of the profiling epic (issue #72) needs a real
    // `wgpu::Device`/`wgpu::Queue` alongside a real `WgpuAtlas`/
    // `SurfaceRegistry` in `flamegraph_gpu.rs`'s own tests (outside
    // `platform::cross`) to exercise `DeepCaptureRecorder::finish`'s texture
    // readback end-to-end, the same reason `surface_registry` below is
    // already `pub(crate)` rather than `pub(super)`.
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(super) instance: wgpu::Instance,

    // The globals and color-adjustment uniforms are NOT shared here, on
    // purpose: every window's renderer dedups their uploads against its own
    // last-written value (`uploaded_globals`), which is only sound if each
    // window owns the buffer it compares against. Sharing one buffer across
    // windows let window B's viewport overwrite window A's while A's dedup
    // guard still said "already uploaded" — A then rendered every frame
    // against B's viewport size until something re-wrote it, presenting as
    // shifted/scaled content with hit testing unaffected. They now live on
    // `WgpuRenderer`, one pair per window.
    pub(super) quads_buffer: Mutex<wgpu::Buffer>,
    pub(super) shadows_buffer: Mutex<wgpu::Buffer>,
    pub(super) backdrop_filters_buffer: Mutex<wgpu::Buffer>,
    pub(super) underlines_buffer: Mutex<wgpu::Buffer>,
    pub(super) mono_sprites_buffer: Mutex<wgpu::Buffer>,
    pub(super) poly_sprites_buffer: Mutex<wgpu::Buffer>,
    pub(super) paths_vertices_buffer: Mutex<wgpu::Buffer>,
    /// The `Scene::generation` whose flat arrays the seven buffers above hold,
    /// zero for none. Kept here, beside the buffers, because every window's
    /// renderer writes into the same ones.
    pub(super) uploaded_scene: AtomicU64,

    pub(crate) surface_registry: Arc<SurfaceRegistry>,

    /// Maximum number of frames the GPU can queue ahead before blocking.
    pub(crate) desired_maximum_frame_latency: u32,

    /// Guards swapchain reconfiguration against concurrent queue submission.
    ///
    /// `Surface::configure` waits for the device to go idle and fails with
    /// `GpuWaitTimeout` if anything submits while it waits -- wgpu-core treats a
    /// non-empty queue after the wait as proof that "another thread is submitting
    /// at the same time". Because `WgpuSurfaceHandle` hands out clones of this
    /// device and queue, every external render thread is such a submitter.
    ///
    /// External render threads hold a **read** guard across render + submit
    /// (`WgpuSurfaceHandle::submit_guard`); `Surface::configure` call sites hold
    /// the **write** guard (`WgpuRenderer::reconfigure_surface`). Read guards do
    /// not block each other, so any number of surfaces keep rendering at
    /// independent rates; only reconfiguration (resize) serializes against them.
    ///
    /// The renderer's own submits deliberately do NOT take a read guard: they run
    /// on the same thread as `configure`, so guarding them would self-deadlock.
    pub(crate) gpu_submit_lock: Arc<parking_lot::RwLock<()>>,

    /// Set once the device is lost; see [`watch_device_loss`].
    pub(crate) device_lost: Arc<AtomicBool>,
}

impl WgpuContext {
    pub fn new(options: &WgpuOptions) -> anyhow::Result<Self> {
        // Release builds drop wgpu's optional validation. wgpu's default keeps
        // `VALIDATION_INDIRECT_CALL` on even in release, which validates every
        // indirect draw on the CPU inside `CommandEncoder::finish`; the
        // renderer's indirect args all come from its own culling passes
        // (Helio#308). Debug builds keep full validation, and `WGPU_*`
        // environment variables (e.g. `WGPU_VALIDATION_INDIRECT_CALL=1`)
        // override either.
        let flags = if cfg!(debug_assertions) {
            wgpu::InstanceFlags::debugging()
        } else {
            wgpu::InstanceFlags::empty()
        }
        .with_env();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: options.backends,
            flags,
            // `with_env` so `WGPU_DX12_COMPILER` is honoured (the plain default is always Auto).
            backend_options: wgpu::BackendOptions::default().with_env(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });

        // On WASM, adapter enumeration is async and pollster::block_on panics
        // (Condvar::wait not supported). Return an error so CrossPlatform defers
        // to the spawn_local path in run().
        #[cfg(target_family = "wasm")]
        {
            let _ = instance;
            let _ = options;
            anyhow::bail!("WgpuContext requires async initialization on WASM");
        }

        // ============ Native-only path below ============
        #[cfg(not(target_family = "wasm"))]
        Self::with_instance(instance, options, None)
    }

    /// A context whose adapter can present to `window`, or `None` if this
    /// one's already can.
    ///
    /// [`Self::new`] runs before there is a window, so on a machine with two
    /// GPUs it can rank first the one that has no way to the display.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn presenting_to(
        &self,
        options: &WgpuOptions,
        window: &winit::window::Window,
    ) -> anyhow::Result<Option<Self>> {
        // The host's factory chose this GPU for reasons of its own.
        if options.gpu_factory.is_some() {
            return Ok(None);
        }
        let surface = self.instance.create_surface(window)?;
        if self.adapter.is_surface_supported(&surface) {
            return Ok(None);
        }
        let info = self.adapter.get_info();
        log::warn!(
            "{} ({:?}) cannot present to the window; looking for a GPU that can",
            info.name,
            info.backend
        );
        Self::with_instance(self.instance.clone(), options, Some(&surface)).map(Some)
    }

    #[cfg(not(target_family = "wasm"))]
    fn with_instance(
        instance: wgpu::Instance,
        options: &WgpuOptions,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> anyhow::Result<Self> {
        // Features WGPUI itself needs for its rendering pipeline.
        let wgpui_features = wgpu::Features::TEXTURE_BINDING_ARRAY
            | wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING
            | wgpu::Features::PRIMITIVE_INDEX
            | wgpu::Features::INDIRECT_FIRST_INSTANCE;

        let required_features = wgpui_features | options.additional_features;

        if let Some(factory) = &options.gpu_factory {
            // What the usual path below also requires.
            let features = required_features
                | wgpu::Features::MULTI_DRAW_INDIRECT_COUNT
                | wgpu::Features::TIMESTAMP_QUERY
                | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
            match factory(features) {
                Some(Ok((instance, adapter, device, queue))) => {
                    return Self::create_buffers(
                        instance,
                        adapter,
                        device,
                        queue,
                        options.desired_maximum_frame_latency,
                    );
                }
                Some(Err(error)) => {
                    log::warn!("The host's GPU could not be made, using the usual one: {error:#}")
                }
                None => {}
            }
        }

        let adapters = pollster::block_on(instance.enumerate_adapters(options.backends));
        let found: Vec<_> = (adapters.iter())
            .map(|adapter| (adapter.get_info(), adapter.features()))
            .collect();

        // On macOS, some features are optional — prefer adapters that expose them
        // but do not require them, since Metal may not advertise them on all hardware.
        // On all other platforms, require them outright.
        let profiling_features = wgpu::Features::MULTI_DRAW_INDIRECT_COUNT
            | wgpu::Features::TIMESTAMP_QUERY
            | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        let (required_features, optional_features) = if cfg!(target_os = "macos") {
            (required_features, profiling_features)
        } else {
            (required_features | profiling_features, wgpu::Features::empty())
        };
        let candidates: Vec<_> = (adapters.iter())
            .map(|adapter| {
                let info = adapter.get_info();
                AdapterCandidate {
                    backend: info.backend,
                    device_type: info.device_type,
                    capable: adapter.features().contains(required_features),
                    presents: surface
                        .is_none_or(|surface| adapter.is_surface_supported(surface)),
                    has_optional: adapter.features().contains(optional_features),
                }
            })
            .collect();
        let chosen = choose_adapter(
            &candidates,
            options.power_preference,
            options.preferred_backends,
        );
        let adapter = chosen
            .and_then(|index| adapters.into_iter().nth(index))
            .ok_or_else(|| no_usable_gpu(&found, required_features))?;
        let device_features = required_features | (adapter.features() & optional_features);

        // PIPELINE_STATISTICS_QUERY is best-effort on every platform (unlike
        // TIMESTAMP_QUERY/TIMESTAMP_QUERY_INSIDE_ENCODERS above, which are
        // already required outright on non-macOS): cross-backend wgpu 30
        // support for it is thin, so it's runtime-checked rather than folded
        // into `required_features` even on non-macOS.
        #[cfg(feature = "flamegraph")]
        let device_features = {
            let pipeline_statistics_query = wgpu::Features::PIPELINE_STATISTICS_QUERY;
            if adapter.features().contains(pipeline_statistics_query) {
                device_features | pipeline_statistics_query
            } else {
                device_features
            }
        };

        let ray_queries_enabled = options.hardware_ray_queries
            && adapter
                .features()
                .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY);
        if options.hardware_ray_queries && !ray_queries_enabled {
            log::warn!(
                "Hardware ray queries were requested but the selected adapter does not support them"
            );
        }
        let device_features = if ray_queries_enabled {
            device_features | wgpu::Features::EXPERIMENTAL_RAY_QUERY
        } else {
            device_features
        } | (adapter.features() & options.optional_features);
        let descriptor = wgpu::DeviceDescriptor {
                label: None,
                required_features: device_features,
                // The unsafe acknowledgement is reachable only through the
                // explicit, persisted experimental-feature opt-in above.
                experimental_features: if ray_queries_enabled {
                    unsafe { wgpu::ExperimentalFeatures::enabled() }
                } else {
                    wgpu::ExperimentalFeatures::disabled()
                },
                required_limits: wgpu::Limits {
                    max_binding_array_elements_per_shader_stage: 512,
                    ..adapter.limits()
                },
                ..Default::default()
        };
        let (device, queue) = match &options.device_factory {
            Some(factory) => factory(&adapter, &descriptor)?,
            None => pollster::block_on(adapter.request_device(&descriptor))?,
        };

        Self::create_buffers(
            instance,
            adapter,
            device,
            queue,
            options.desired_maximum_frame_latency,
        )
    }

    /// Async constructor for WASM. Enumerates adapters and creates device+buffers
    /// without blocking (pollster::block_on panics on WASM's no_threads impl).
    #[cfg(target_family = "wasm")]
    pub async fn new_async(options: &WgpuOptions) -> anyhow::Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: options.backends,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });

        let wgpui_features = wgpu::Features::empty();

        let required_features = wgpui_features | options.additional_features;

        let adapters = instance.enumerate_adapters(options.backends).await;

        let adapter = adapters
            .into_iter()
            .find(|adapter| adapter.features().contains(required_features))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No adapter available with required features: {:?}",
                    required_features
                )
            })?;

        let ray_queries_enabled = options.hardware_ray_queries
            && adapter
                .features()
                .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY);
        let device_features = if ray_queries_enabled {
            required_features | wgpu::Features::EXPERIMENTAL_RAY_QUERY
        } else {
            required_features
        } | (adapter.features() & options.optional_features);

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: None,
                required_features: device_features,
                experimental_features: if ray_queries_enabled {
                    unsafe { wgpu::ExperimentalFeatures::enabled() }
                } else {
                    wgpu::ExperimentalFeatures::disabled()
                },
                required_limits: wgpu::Limits {
                    max_binding_array_elements_per_shader_stage: 512,
                    ..adapter.limits()
                },
                ..Default::default()
            })
            .await?;

        Self::create_buffers(
            instance,
            adapter,
            device,
            queue,
            options.desired_maximum_frame_latency,
        )
    }

    /// The context around a new device: its shared buffers and loss watcher.
    /// Used by both the sync (native) and async (WASM) constructors.
    fn create_buffers(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        desired_maximum_frame_latency: u32,
    ) -> anyhow::Result<Self> {
        let device_lost = watch_device_loss(&device);

        // Phase 4 of the profiling epic (issue #60/#71) reads these seven
        // fixed buffers back via `copy_buffer_to_buffer` during a triggered
        // GPU deep capture (see `DeepCaptureBufferKind`), which requires
        // `COPY_SRC` on the source buffer or wgpu's validator rejects the
        // encoder outright. Add it only when the capture code that actually
        // needs it is compiled in.
        #[cfg(feature = "flamegraph")]
        let deep_capture_readback = wgpu::BufferUsages::COPY_SRC;
        #[cfg(not(feature = "flamegraph"))]
        let deep_capture_readback = wgpu::BufferUsages::empty();

        // Small, because `ensure_buffer_size` grows them: most windows draw
        // nearly everything from layer slabs, and some of these stay empty.
        let instance_buffer = |label| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: 64 * 1024,
                usage: wgpu::BufferUsages::VERTEX
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::STORAGE
                    | deep_capture_readback,
                mapped_at_creation: false,
            })
        };
        let quads_buffer = instance_buffer("Quads Buffer");
        let mono_sprites_buffer = instance_buffer("Monosprites Buffer");
        let shadows_buffer = instance_buffer("Shadows Buffer");
        let backdrop_filters_buffer = instance_buffer("Backdrop Filters Buffer");
        let underlines_buffer = instance_buffer("Underlines Buffer");
        let poly_sprites_buffer = instance_buffer("Poly Sprites Buffer");
        let paths_vertices_buffer = instance_buffer("Path Vertices Buffer");

        Ok(Self {
            adapter,
            device,
            queue,
            instance,
            quads_buffer: Mutex::new(quads_buffer),
            shadows_buffer: Mutex::new(shadows_buffer),
            backdrop_filters_buffer: Mutex::new(backdrop_filters_buffer),
            underlines_buffer: Mutex::new(underlines_buffer),
            mono_sprites_buffer: Mutex::new(mono_sprites_buffer),
            poly_sprites_buffer: Mutex::new(poly_sprites_buffer),
            paths_vertices_buffer: Mutex::new(paths_vertices_buffer),
            uploaded_scene: AtomicU64::new(0),
            surface_registry: Arc::new(SurfaceRegistry::new()),
            desired_maximum_frame_latency,
            gpu_submit_lock: Arc::new(parking_lot::RwLock::new(())),
            device_lost,
        })
    }

    /// Whether the device was lost (a driver reset, a removed GPU). Nothing
    /// made on it works again; the platform replaces the whole context.
    pub(crate) fn is_lost(&self) -> bool {
        self.device_lost.load(Ordering::Acquire)
    }
}

/// Watch `device` for loss, returning the flag its lost callback sets.
///
/// Errors no error scope caught panic, as wgpu's default handler does, until
/// the device is lost; after that every call on it fails and the errors are
/// the loss's echo, so they are only logged while the platform rebuilds on a
/// new device. A device has one slot for each callback: code sharing this
/// device reads the loss from [`crate::WgpuSurfaceHandle::device_lost_flag`]
/// rather than installing its own.
fn watch_device_loss(device: &wgpu::Device) -> Arc<AtomicBool> {
    let lost = Arc::new(AtomicBool::new(false));
    let flag = lost.clone();
    device.set_device_lost_callback(move |reason, message| {
        flag.store(true, Ordering::Release);
        log::error!("GPU device lost ({reason:?}): {message}");
    });
    let flag = lost.clone();
    device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
        if flag.load(Ordering::Acquire) {
            log::debug!("GPU error after the device was lost: {error}");
        } else {
            panic!("wgpu error: {error}");
        }
    }));
    lost
}

impl WgpuContext {
    /// Sum of every fixed-size buffer's `wgpu::Buffer::size()` (Phase 3 of
    /// the profiling epic, issue #59). A poisoned mutex (meaning some other
    /// thread already panicked while holding it) is treated as contributing
    /// zero rather than panicking here too -- a memory query should never
    /// itself be the thing that brings down an already-degraded process.
    #[cfg(feature = "flamegraph")]
    pub(crate) fn fixed_buffer_memory_usage(&self) -> u64 {
        // The globals and color-adjustment uniforms are per-renderer now
        // (see the struct field comment); they are accounted by
        // `WgpuRenderer`'s own reporting, not here.
        buffer_size_or_zero(&self.quads_buffer)
            + buffer_size_or_zero(&self.shadows_buffer)
            + buffer_size_or_zero(&self.backdrop_filters_buffer)
            + buffer_size_or_zero(&self.underlines_buffer)
            + buffer_size_or_zero(&self.mono_sprites_buffer)
            + buffer_size_or_zero(&self.poly_sprites_buffer)
            + buffer_size_or_zero(&self.paths_vertices_buffer)
    }
}

#[cfg(feature = "flamegraph")]
fn buffer_size_or_zero(buffer: &Mutex<wgpu::Buffer>) -> u64 {
    buffer.lock().size()
}

/// Bytes per texel for `format`, for GPU memory accounting (Phase 3 of the
/// profiling epic, issue #59). Falls back to 4 (the size of every format
/// WGPUI actually creates textures with) for the handful of combined
/// depth/stencil formats where `block_copy_size` needs an aspect to answer
/// -- none of WGPUI's own textures use those formats, so this only matters
/// for correctness-in-principle, not any real texture this crate creates.
#[cfg(feature = "flamegraph")]
pub(super) fn texel_size(format: wgpu::TextureFormat) -> u64 {
    format.block_copy_size(None).unwrap_or(4) as u64
}

/// Total bytes backing a texture: every mip level's `width * height *
/// texel_size`, times array/depth layers. WGPUI only ever creates
/// single-mip, single-layer 2D textures today, so this is normally just
/// `width * height * texel_size`; the general form costs nothing extra to
/// write and stays correct if that ever changes.
#[cfg(feature = "flamegraph")]
pub(super) fn texture_memory_bytes(texture: &wgpu::Texture) -> u64 {
    let bytes_per_texel = texel_size(texture.format());
    let mut total = 0u64;
    for mip in 0..texture.mip_level_count() {
        let width = (texture.width() >> mip).max(1) as u64;
        let height = (texture.height() >> mip).max(1) as u64;
        total += width * height * bytes_per_texel;
    }
    total * (texture.depth_or_array_layers() as u64)
}

/// Ensures a buffer is large enough to hold the required size.
/// If the buffer is too small, it will be recreated with the new size.
pub(super) fn ensure_buffer_size(
    device: &wgpu::Device,
    buffer: &Mutex<wgpu::Buffer>,
    required_size: u64,
    label: &str,
) {
    let mut buffer_guard = buffer.lock();
    let current_size = buffer_guard.size();
    if current_size < required_size {
        // Recreate buffer with new size (add some headroom to avoid frequent reallocations)
        let new_size = (required_size * 3 / 2).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
        *buffer_guard = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: new_size,
            usage: buffer_guard.usage(),
            mapped_at_creation: false,
        });
    }
}

#[cfg(test)]
mod device_loss_tests {
    use super::{WgpuContext, WgpuOptions};

    /// A buffer wgpu rejects (mappable for reading and a storage buffer).
    fn invalid_buffer(device: &wgpu::Device) {
        let _ = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("invalid"),
            size: 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
    }

    #[test]
    fn a_lost_device_is_noticed_and_its_errors_do_not_panic() {
        let Ok(context) = WgpuContext::new(&WgpuOptions::default()) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };
        assert!(!context.is_lost());
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            invalid_buffer(&context.device)
        }));
        assert!(
            caught.is_err(),
            "a GPU error panics while the device is alive"
        );

        // `destroy` reports the loss through the same callback a driver
        // reset does.
        context.device.destroy();
        let _ = context.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        assert!(context.is_lost());
        // Now errors are the loss's echo: logged, not a panic.
        invalid_buffer(&context.device);
    }
}

#[cfg(all(test, feature = "flamegraph"))]
mod tests {
    use super::{ContextSlot, WgpuContext, WgpuOptions, texel_size};

    #[test]
    fn a_context_that_cannot_be_made_says_why() {
        let (slot, error) = ContextSlot::open(&WgpuOptions {
            backends: wgpu::Backends::empty(),
            ..WgpuOptions::default()
        });
        assert!(slot.get().is_none());
        assert_eq!(error.as_deref(), Some("no graphics card was found"));

        // A device the host cannot make is a reason too.
        let (slot, error) = ContextSlot::open(&WgpuOptions {
            device_factory: Some(std::sync::Arc::new(|_, _| anyhow::bail!("the driver is broken"))),
            ..WgpuOptions::default()
        });
        assert!(slot.get().is_none());
        let error = error.expect("a reason");
        // There is no card at all on some test machines.
        assert!(
            ["the driver is broken", "no graphics card was found"].contains(&error.as_str())
                || error.contains(" lacks "),
            "{error}"
        );
    }

    #[test]
    fn a_card_that_is_not_enough_is_named_with_what_it_lacks() {
        let mut info = wgpu::AdapterInfo::new(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Vulkan);
        info.name = "Old Card".into();
        info.driver = "old driver".into();
        info.driver_info = "1.2".into();
        let required = wgpu::Features::PRIMITIVE_INDEX | wgpu::Features::TIMESTAMP_QUERY;
        let error = super::no_usable_gpu(&[(info, wgpu::Features::TIMESTAMP_QUERY)], required);
        assert_eq!(
            error.to_string(),
            "Old Card (Vulkan, driver old driver 1.2) lacks PRIMITIVE_INDEX"
        );
    }

    // `texture_memory_bytes`/atlas/surface-registry memory accounting all
    // ultimately reduce to `texel_size`, and that's the one piece testable
    // without a real `wgpu::Device` (`wgpu::TextureFormat` is a plain enum,
    // no adapter/device required).
    #[test]
    fn texel_size_matches_known_format_sizes() {
        assert_eq!(texel_size(wgpu::TextureFormat::R8Unorm), 1);
        assert_eq!(texel_size(wgpu::TextureFormat::Rgba8Unorm), 4);
        assert_eq!(texel_size(wgpu::TextureFormat::Bgra8UnormSrgb), 4);
        assert_eq!(texel_size(wgpu::TextureFormat::Rgba16Float), 8);
    }

    // Regression test for a real crash: phase 4's own `finish_and_poll_...`
    // test in `flamegraph_gpu.rs` proved the *readback logic* works, but it
    // built its own throwaway source buffer with `COPY_SRC` set explicitly --
    // it never exercised these seven *actual* fixed buffers this file
    // creates, so it couldn't have caught (and didn't catch) that they were
    // missing `COPY_SRC` until this fix. That gap let a `copy_buffer_to_buffer`
    // from any of them hard-panic the whole app the first time a deep capture
    // ran, in any real (non-test) binary. This test goes through the real
    // `WgpuContext::new` construction path -- the actual bug location -- and
    // uses a push/pop error scope (rather than relying on `wgpu`'s default
    // uncaptured-error handler, which is what panicked in the field) so a
    // regression here fails the assertion cleanly instead of aborting the
    // test process.
    #[test]
    fn fixed_buffers_created_with_flamegraph_feature_support_copy_buffer_to_buffer_readback() {
        let Ok(context) = WgpuContext::new(&WgpuOptions::default()) else {
            eprintln!(
                "skipping fixed_buffers_created_with_flamegraph_feature_support_copy_buffer_to_buffer_readback: no wgpu adapter available in this environment"
            );
            return;
        };

        let buffers: [(&str, &parking_lot::Mutex<wgpu::Buffer>); 6] = [
            ("quads_buffer", &context.quads_buffer),
            ("shadows_buffer", &context.shadows_buffer),
            ("underlines_buffer", &context.underlines_buffer),
            ("mono_sprites_buffer", &context.mono_sprites_buffer),
            ("poly_sprites_buffer", &context.poly_sprites_buffer),
            ("backdrop_filters_buffer", &context.backdrop_filters_buffer),
        ];

        for (label, buffer) in buffers {
            assert_copy_buffer_to_buffer_read_accepted(&context, label, buffer);
        }

        // `paths_vertices_buffer` uses `STORAGE | COPY_DST` (no `VERTEX`) as its
        // base usage, so it's checked separately rather than folded into the
        // array above (which assumes the six `VERTEX`-based buffers' uniform
        // shape) -- still the same `deep_capture_readback` flag, same bug class.
        assert_copy_buffer_to_buffer_read_accepted(
            &context,
            "paths_vertices_buffer",
            &context.paths_vertices_buffer,
        );
    }

    fn assert_copy_buffer_to_buffer_read_accepted(
        context: &WgpuContext,
        label: &str,
        buffer: &parking_lot::Mutex<wgpu::Buffer>,
    ) {
        let error_scope = context
            .device
            .push_error_scope(wgpu::ErrorFilter::Validation);

        let source = buffer.lock();
        let staging = context.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("regression_test_staging_buffer"),
            size: source.size(),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_buffer_to_buffer(&source, 0, &staging, 0, source.size());
        drop(source);
        context.queue.submit(Some(encoder.finish()));

        let error = pollster::block_on(error_scope.pop());
        assert!(
            error.is_none(),
            "{label} should accept a copy_buffer_to_buffer read (COPY_SRC), got: {error:?}"
        );
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod adapter_ranking_tests {
    use super::{AdapterCandidate, choose_adapter};
    use wgpu::{Backend, Backends, DeviceType, PowerPreference};

    fn adapter(device_type: DeviceType) -> AdapterCandidate {
        AdapterCandidate {
            backend: Backend::Vulkan,
            device_type,
            capable: true,
            presents: true,
            has_optional: false,
        }
    }

    fn choose(candidates: &[AdapterCandidate], preference: PowerPreference) -> Option<usize> {
        choose_adapter(candidates, preference, Backends::empty())
    }

    #[test]
    fn the_power_preference_picks_the_kind_of_gpu() {
        let adapters = [
            adapter(DeviceType::Cpu),
            adapter(DeviceType::IntegratedGpu),
            adapter(DeviceType::DiscreteGpu),
        ];
        assert_eq!(choose(&adapters, PowerPreference::HighPerformance), Some(2));
        assert_eq!(choose(&adapters, PowerPreference::LowPower), Some(1));
    }

    #[test]
    fn a_gpu_that_cannot_present_is_passed_over() {
        let discrete = AdapterCandidate {
            presents: false,
            ..adapter(DeviceType::DiscreteGpu)
        };
        let adapters = [discrete, adapter(DeviceType::IntegratedGpu)];
        assert_eq!(choose(&adapters, PowerPreference::HighPerformance), Some(1));
        assert_eq!(choose(&[discrete], PowerPreference::HighPerformance), None);
    }

    #[test]
    fn a_gpu_without_the_required_features_is_passed_over() {
        let discrete = AdapterCandidate {
            capable: false,
            ..adapter(DeviceType::DiscreteGpu)
        };
        let adapters = [discrete, adapter(DeviceType::IntegratedGpu)];
        assert_eq!(choose(&adapters, PowerPreference::HighPerformance), Some(1));
    }

    #[test]
    fn a_preferred_backend_comes_before_the_kind_of_gpu() {
        let integrated = AdapterCandidate {
            backend: Backend::Dx12,
            ..adapter(DeviceType::IntegratedGpu)
        };
        let adapters = [adapter(DeviceType::DiscreteGpu), integrated];
        assert_eq!(
            choose_adapter(&adapters, PowerPreference::HighPerformance, Backends::DX12),
            Some(1)
        );
    }
}
