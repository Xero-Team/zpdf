//! GPU context: instance / adapter / device / queue init for headless rendering.
//!
//! Created once and reused across pages (and, later, viewer frames). Adapter and
//! device requests are async; we block on them with `pollster` so the public API
//! stays synchronous and matches the CPU backend's ergonomics.

use std::sync::{Arc, Mutex};

use crate::pipelines::Pipelines;
use crate::WgpuRenderError;

/// Color render-target format. **Linear `Rgba8Unorm`, deliberately not sRGB.**
/// tiny-skia (the CPU oracle) blends in stored-gamma byte space; an sRGB target
/// would blend in linear and every antialiased/blended pixel would diverge.
pub const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Stencil-only format used for clip masks.
pub const STENCIL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Stencil8;

/// Keep the native loader alive across independent headless renderers. Creating
/// and dropping separate instances concurrently can race in the system Vulkan
/// loader (observed in vkCreateDevice/dlclose on Linux software adapters).
/// Devices, queues and render resources still belong to each GpuContext.
fn headless_instance(gl_fallback: bool) -> wgpu::Instance {
    #[cfg(not(target_arch = "wasm32"))]
    {
        static PRIMARY: std::sync::OnceLock<wgpu::Instance> = std::sync::OnceLock::new();
        static GL: std::sync::OnceLock<wgpu::Instance> = std::sync::OnceLock::new();
        let slot = if gl_fallback { &GL } else { &PRIMARY };
        slot.get_or_init(|| {
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            // Enumerating GLES can make its EGL context current even when a
            // Vulkan adapter wins. Concurrent headless requests then panic with
            // EGL_BAD_ACCESS on some desktop drivers. Try native backends first.
            descriptor.backends = if gl_fallback {
                wgpu::Backends::GL
            } else {
                wgpu::Backends::PRIMARY
            };
            wgpu::Instance::new(descriptor.with_env())
        })
        .clone()
    }
    // Browser handles are not Send + Sync and cannot live in a native static.
    #[cfg(target_arch = "wasm32")]
    {
        let _ = gl_fallback;
        wgpu::Instance::default()
    }
}

/// Which adapter a [`GpuContext`] is bound to, and the device settings that
/// affect its numbers.
///
/// Recorded because a GPU timing is uninterpretable without it. `request_adapter`
/// picks an adapter silently, and a machine can present several: this repo's
/// development machine exposes a remote-desktop mirror and an Android-emulator
/// adapter alongside the real GPU. A benchmark result that does not name its
/// adapter cannot be compared against anything — including a rerun of itself.
///
/// Also carries the settings that change rendering *and* timing: MSAA level
/// (`sample_count`), the texture-dimension cap, and whether timestamp queries
/// are available at all (without them `last_gpu_time_ns()` is permanently
/// `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterIdentity {
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    /// `wgpu::DeviceType` rendered as text (`"DiscreteGpu"`, `"Cpu"`, ...).
    pub device_type: String,
    /// `wgpu::Backend` rendered as text (`"Vulkan"`, `"Dx12"`, ...).
    pub backend: String,
    pub driver: String,
    pub driver_info: String,
    /// MSAA level actually in use (4, 2, or 1).
    pub sample_count: u32,
    pub max_texture_dim: u32,
    /// False means GPU pass timing is unavailable and `last_gpu_time_ns()` will
    /// always be `None` — not a bug, an adapter capability.
    pub timestamps_supported: bool,
}

impl AdapterIdentity {
    /// Stable one-line fingerprint for a baseline artifact, containing only the
    /// fields that change a measurement.
    ///
    /// Deliberately excludes `driver_info` (which carries a version string that
    /// moves on its own) — compare on this, and keep the full record for context.
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|msaa{}|maxdim{}|timestamps={}",
            self.name,
            self.backend,
            self.driver,
            self.sample_count,
            self.max_texture_dim,
            self.timestamps_supported
        )
    }

    /// True for software/CPU adapters (`ZPDF_GPU_FORCE_FALLBACK=1`, or a machine
    /// with no usable GPU). Their timings describe the fallback path, not GPU
    /// rendering, so a baseline must not be compared across this boundary.
    pub fn is_software(&self) -> bool {
        self.device_type == "Cpu"
    }

    /// Human-readable multi-line block for a report header.
    pub fn describe(&self) -> String {
        format!(
            "{}\n  backend: {}   device type: {}\n  driver: {} ({})\n  \
             msaa x{}   max texture dim: {}   timestamps: {}",
            self.name,
            self.backend,
            self.device_type,
            self.driver,
            self.driver_info,
            self.sample_count,
            self.max_texture_dim,
            if self.timestamps_supported {
                "available"
            } else {
                "UNAVAILABLE — GPU pass time will be None"
            }
        )
    }
}

/// Shared GPU device state.
pub struct GpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    /// Always [`COLOR_FORMAT`]; carried for pipeline construction.
    pub target_format: wgpu::TextureFormat,
    /// 4 when MSAA-x4 is supported on both color and stencil, else 1.
    pub sample_count: u32,
    /// Adapter's `max_texture_dimension_2d`; pages/images beyond this are rejected.
    pub max_texture_dim: u32,
    /// Built-once render pipelines.
    pub pipelines: Pipelines,
    /// True when the adapter supports `Features::TIMESTAMP_QUERY` (requested at
    /// device creation). GPU pass timing is unavailable (silently `None`) when
    /// this is false, rather than failing the render.
    pub timestamps_supported: bool,
    /// Nanoseconds per timestamp tick (`Queue::get_timestamp_period`); only
    /// meaningful when `timestamps_supported`.
    pub timestamp_period: f32,
    /// Most recent device-level error (e.g. out-of-memory on a too-large page).
    /// Set by the uncaptured-error handler instead of wgpu's default panic, so a
    /// render can fail with a [`WgpuRenderError`] rather than abort the process.
    device_error: Arc<Mutex<Option<String>>>,
    /// Which adapter this context is bound to — see [`AdapterIdentity`].
    identity: AdapterIdentity,
}

impl GpuContext {
    /// Initialize a headless context (no window, no surface). Blocks on the async
    /// adapter/device requests via `pollster`.
    pub fn new_headless() -> Result<Self, WgpuRenderError> {
        let force_fallback = std::env::var("ZPDF_GPU_FORCE_FALLBACK")
            .map(|v| v == "1")
            .unwrap_or(false);
        pollster::block_on(Self::new_headless_async(force_fallback))
    }

    async fn new_headless_async(force_fallback: bool) -> Result<Self, WgpuRenderError> {
        let mut instance = headless_instance(false);
        let options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: force_fallback,
            compatible_surface: None,
            // wgpu 30: limit bucketing maps the adapter's limits into a small
            // set of predefined buckets, intended to resist fingerprinting in
            // browsers that expose wgpu to untrusted content. We want the real
            // adapter limits (e.g. max_texture_dimension_2d, raised below), so
            // leave this off — zpdf is not an untrusted-content host.
            apply_limit_buckets: false,
        };
        let adapter = match instance.request_adapter(&options).await {
            Ok(adapter) => adapter,
            Err(_) if !cfg!(target_arch = "wasm32") && wgpu::Backends::from_env().is_none() => {
                // Keep older GLES-only machines working, and respect explicit
                // WGPU_BACKEND choices instead of silently overriding them.
                instance = headless_instance(true);
                instance
                    .request_adapter(&options)
                    .await
                    .map_err(|_| WgpuRenderError::NoAdapter)?
            }
            Err(_) => return Err(WgpuRenderError::NoAdapter),
        };

        // Raise the texture-dimension cap from the downlevel default (2048) to the
        // adapter maximum so large pages / high-DPI images don't trip a validation
        // error. Other limits stay at downlevel defaults for broad compatibility.
        let adapter_limits = adapter.limits();
        let max_texture_dim = adapter_limits.max_texture_dimension_2d;
        let mut required_limits = wgpu::Limits::downlevel_defaults();
        required_limits.max_texture_dimension_2d = max_texture_dim;

        // Note: 8x/16x MSAA (via TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES) was tried
        // and measured *worse* for dense CJK text — tiny-skia's AA blends in a
        // different space than the GPU's linear box-filter resolve, so finer
        // sampling exposes more midtone mismatches. 4x is the better operating point.
        //
        // TIMESTAMP_QUERY (GPU pass timing, P3.8) is requested only if the adapter
        // actually supports it — some software/fallback adapters don't, and it's
        // purely additive telemetry, never load-bearing for rendering.
        // `write_timestamp` is called directly on the encoder (between passes,
        // not via a pass descriptor), which wgpu 29 gates behind the more
        // specific TIMESTAMP_QUERY_INSIDE_ENCODERS bit in addition to the base
        // TIMESTAMP_QUERY feature — both must be present and requested together.
        let timing_features =
            wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        let timestamps_supported = adapter.features().contains(timing_features);
        let requested_features = if timestamps_supported {
            timing_features
        } else {
            wgpu::Features::empty()
        };
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("zpdf-device"),
                required_features: requested_features,
                required_limits,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
                default_queue: Default::default(),
            })
            .await
            .map_err(|e| WgpuRenderError::Wgpu(format!("request_device: {e}")))?;
        let timestamp_period = if timestamps_supported {
            queue.get_timestamp_period()
        } else {
            0.0
        };

        // Probe required usages so we error cleanly on exotic adapters rather than
        // silently mis-rendering.
        let color_feat = adapter.get_texture_format_features(COLOR_FORMAT);
        if !color_feat
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC)
        {
            return Err(WgpuRenderError::Unsupported(
                "Rgba8Unorm RENDER_ATTACHMENT|COPY_SRC".into(),
            ));
        }
        let stencil_feat = adapter.get_texture_format_features(STENCIL_FORMAT);
        if !stencil_feat
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(WgpuRenderError::Unsupported(
                "Stencil8 RENDER_ATTACHMENT".into(),
            ));
        }

        // MSAA requires color *and* stencil to share the sample count. Pick the
        // highest mutually-supported level: finer coverage steps bring the GPU's
        // sampled AA closer to tiny-skia's analytic AA, which matters for dense
        // text (CJK) where glyph-edge pixels dominate the CPU<->GPU diff (R1).
        // 4x is the spec-guaranteed max for Rgba8Unorm and the best AA match to the
        // CPU oracle (see note above). Fall back only if even 4x is unavailable.
        let supports = |flag| color_feat.flags.contains(flag) && stencil_feat.flags.contains(flag);
        let sample_count = if supports(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4) {
            4
        } else if supports(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X2) {
            2
        } else {
            1
        };
        if sample_count < 4 {
            tracing::warn!(
                sample_count,
                "MSAA-x4 unavailable on this adapter (worse AA)"
            );
        }

        let info = adapter.get_info();
        let identity = AdapterIdentity {
            name: info.name,
            vendor: info.vendor,
            device: info.device,
            device_type: format!("{:?}", info.device_type),
            backend: format!("{:?}", info.backend),
            driver: info.driver,
            driver_info: info.driver_info,
            sample_count,
            max_texture_dim,
            timestamps_supported,
        };

        tracing::debug!(
            adapter = %identity.name,
            backend = %identity.backend,
            device_type = %identity.device_type,
            driver = %identity.driver,
            sample_count,
            max_texture_dim,
            timestamps_supported,
            "zpdf wgpu context initialized"
        );
        if identity.is_software() {
            tracing::warn!(
                adapter = %identity.name,
                "zpdf wgpu bound to a SOFTWARE adapter — timings describe the \
                 fallback path, not GPU rendering"
            );
        }

        let pipelines = Pipelines::build(&device, COLOR_FORMAT, sample_count);

        // Capture device errors (notably OOM on oversized pages) instead of
        // letting wgpu's default handler panic the whole process.
        let device_error = Arc::new(Mutex::new(None));
        {
            let slot = device_error.clone();
            device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
                let msg = e.to_string();
                tracing::error!("wgpu device error: {msg}");
                let mut g = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if g.is_none() {
                    *g = Some(msg);
                }
            }));
        }

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            target_format: COLOR_FORMAT,
            sample_count,
            max_texture_dim,
            pipelines,
            timestamps_supported,
            timestamp_period,
            device_error,
            identity,
        })
    }

    /// Which adapter this context is bound to. Record this alongside any GPU
    /// timing: without it the number cannot be compared to anything.
    pub fn identity(&self) -> &AdapterIdentity {
        &self.identity
    }

    /// Clear any recorded device error (call before starting a page render).
    pub fn clear_error(&self) {
        *self
            .device_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Take the most recent recorded device error, if any.
    pub fn take_error(&self) -> Option<String> {
        self.device_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}
