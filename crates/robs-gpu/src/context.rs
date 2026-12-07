//! Shared `wgpu` device and queue context for headless and UI-integrated rendering.

use std::fmt;
use std::sync::Arc;

use tracing::{debug, info};

use crate::error::{GpuError, GpuResult};

/// Shared handle to a `wgpu` logical device, command queue, and adapter metadata.
///
/// `GpuContext` is cheaply cloneable via internal [`Arc`] handles and can be created
/// either standalone for headless rendering/testing via [`GpuContext::new_headless`]
/// or by wrapping an existing `Device` and `Queue` (for example from `eframe`/`egui_wgpu`)
/// via [`GpuContext::from_device_queue`] for zero-copy texture sharing.
#[derive(Clone)]
pub struct GpuContext {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    adapter_name: String,
}

impl fmt::Debug for GpuContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuContext")
            .field("adapter_name", &self.adapter_name)
            .finish_non_exhaustive()
    }
}

impl GpuContext {
    /// Initializes a headless GPU context without a window surface.
    ///
    /// This first requests a high-performance hardware adapter and, if none is available,
    /// falls back to a software/fallback adapter (`force_fallback_adapter: true`).
    /// The logical device is created with default WebGPU limits.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::AdapterNotFound`] if neither a hardware nor a fallback adapter
    /// is available, or [`GpuError::DeviceRequest`] if device creation fails.
    pub fn new_headless() -> GpuResult<Self> {
        pollster::block_on(Self::new_headless_async())
    }

    async fn new_headless_async() -> GpuResult<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());

        let adapter = match instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
                ..Default::default()
            })
            .await
        {
            Ok(adapter) => adapter,
            Err(hw_err) => {
                debug!(
                    error = %hw_err,
                    "no hardware GPU adapter found; retrying with fallback adapter"
                );
                instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::LowPower,
                        compatible_surface: None,
                        force_fallback_adapter: true,
                        ..Default::default()
                    })
                    .await
                    .map_err(|_| GpuError::AdapterNotFound)?
            }
        };

        let info = adapter.get_info();
        let adapter_name = info.name.clone();

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("robs-gpu-device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            })
            .await
            .map_err(|err| GpuError::DeviceRequest(err.to_string()))?;

        info!(
            adapter = %adapter_name,
            backend = ?info.backend,
            device_type = ?info.device_type,
            "initialized headless wgpu context"
        );

        Ok(Self {
            device: Arc::new(device),
            queue: Arc::new(queue),
            adapter_name,
        })
    }

    /// Wraps an externally owned `wgpu::Device` and `wgpu::Queue`.
    ///
    /// This allows UI hosts such as `eframe`/`egui_wgpu` to share their GPU device
    /// directly with the ROBS compositor without extra texture copies.
    #[must_use]
    pub fn from_device_queue(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        adapter_name: impl Into<String>,
    ) -> Self {
        Self {
            device,
            queue,
            adapter_name: adapter_name.into(),
        }
    }

    /// Returns a reference to the underlying `wgpu::Device`.
    #[must_use]
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// Returns a reference to the underlying `wgpu::Queue`.
    #[must_use]
    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Returns a cloned [`Arc`] handle to the underlying `wgpu::Device`.
    #[must_use]
    pub fn device_arc(&self) -> Arc<wgpu::Device> {
        Arc::clone(&self.device)
    }

    /// Returns a cloned [`Arc`] handle to the underlying `wgpu::Queue`.
    #[must_use]
    pub fn queue_arc(&self) -> Arc<wgpu::Queue> {
        Arc::clone(&self.queue)
    }

    /// Returns the human-readable name of the GPU adapter.
    #[must_use]
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// Creates a bilinear-filtered [`wgpu::Sampler`] using `address_mode` on all axes.
    #[must_use]
    pub fn create_linear_sampler(&self, address_mode: wgpu::AddressMode) -> wgpu::Sampler {
        self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("robs-gpu-linear-sampler"),
            address_mode_u: address_mode,
            address_mode_v: address_mode,
            address_mode_w: address_mode,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        })
    }

    /// Creates a nearest-neighbor [`wgpu::Sampler`] using `address_mode` on all axes.
    #[must_use]
    pub fn create_nearest_sampler(&self, address_mode: wgpu::AddressMode) -> wgpu::Sampler {
        self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("robs-gpu-nearest-sampler"),
            address_mode_u: address_mode,
            address_mode_v: address_mode,
            address_mode_w: address_mode,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_context_clone_and_samplers() {
        let ctx = GpuContext::new_headless().expect("headless GPU context should initialize");
        assert!(!ctx.adapter_name().is_empty());

        let cloned = ctx.clone();
        assert!(Arc::ptr_eq(&ctx.device_arc(), &cloned.device_arc()));
        assert!(Arc::ptr_eq(&ctx.queue_arc(), &cloned.queue_arc()));
        assert_eq!(ctx.adapter_name(), cloned.adapter_name());

        let wrapped = GpuContext::from_device_queue(
            ctx.device_arc(),
            ctx.queue_arc(),
            "shared-egui-adapter",
        );
        assert!(Arc::ptr_eq(&ctx.device_arc(), &wrapped.device_arc()));
        assert!(Arc::ptr_eq(&ctx.queue_arc(), &wrapped.queue_arc()));
        assert_eq!(wrapped.adapter_name(), "shared-egui-adapter");

        let _linear_clamp = ctx.create_linear_sampler(wgpu::AddressMode::ClampToEdge);
        let _linear_repeat = ctx.create_linear_sampler(wgpu::AddressMode::Repeat);
        let _nearest_clamp = ctx.create_nearest_sampler(wgpu::AddressMode::ClampToEdge);
        let _nearest_mirror = ctx.create_nearest_sampler(wgpu::AddressMode::MirrorRepeat);

        let debug_repr = format!("{wrapped:?}");
        assert!(debug_repr.contains("shared-egui-adapter"));
    }
}
