//! Offscreen render targets and double-buffered CPU readback staging rings.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
    mpsc,
};

use crate::context::GpuContext;
use crate::error::{GpuError, GpuResult};

/// Default texture format for compositing render targets (`Rgba8UnormSrgb`).
pub const DEFAULT_TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Number of staging buffers maintained inside a [`ReadbackRing`].
const READBACK_RING_SLOTS: usize = 2;

/// Rounds `unpadded_bytes_per_row` up to the next multiple of
/// [`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`] (256 bytes).
///
/// Returns `None` if rounding up would overflow `u32::MAX`.
#[must_use]
pub const fn align_bytes_per_row(unpadded_bytes_per_row: u32) -> Option<u32> {
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let rem = unpadded_bytes_per_row % align;
    if rem == 0 {
        Some(unpadded_bytes_per_row)
    } else {
        unpadded_bytes_per_row.checked_add(align - rem)
    }
}

/// Strips 256-byte row alignment padding from a mapped staging buffer into `dst`,
/// reusing its existing heap capacity to avoid per-frame `VirtualAlloc`/`VirtualFree`
/// page faults and avoiding redundant zero-fill before full overwrite.
fn strip_row_padding_into(
    padded: &[u8],
    unpadded_bytes_per_row: usize,
    padded_bytes_per_row: usize,
    height: usize,
    dst: &mut Vec<u8>,
) {
    let total_unpadded = unpadded_bytes_per_row * height;
    if unpadded_bytes_per_row == padded_bytes_per_row {
        if dst.len() == total_unpadded {
            dst.copy_from_slice(&padded[..total_unpadded]);
        } else {
            dst.clear();
            dst.reserve(total_unpadded);
            dst.extend_from_slice(&padded[..total_unpadded]);
        }
        return;
    }

    if dst.len() == total_unpadded {
        for row in 0..height {
            let src_start = row * padded_bytes_per_row;
            let dst_start = row * unpadded_bytes_per_row;
            dst[dst_start..dst_start + unpadded_bytes_per_row]
                .copy_from_slice(&padded[src_start..src_start + unpadded_bytes_per_row]);
        }
    } else {
        dst.clear();
        dst.reserve(total_unpadded);
        for row in 0..height {
            let src_start = row * padded_bytes_per_row;
            dst.extend_from_slice(&padded[src_start..src_start + unpadded_bytes_per_row]);
        }
    }
}

/// Strips 256-byte row alignment padding from a mapped staging buffer into a
/// tightly packed byte vector.
fn strip_row_padding(
    padded: &[u8],
    unpadded_bytes_per_row: usize,
    padded_bytes_per_row: usize,
    height: usize,
) -> Vec<u8> {
    let mut out = Vec::new();
    strip_row_padding_into(
        padded,
        unpadded_bytes_per_row,
        padded_bytes_per_row,
        height,
        &mut out,
    );
    out
}

/// An offscreen 2D GPU texture and view usable as both a render attachment and sampled input.
///
/// Textures are created with `RENDER_ATTACHMENT | TEXTURE_BINDING | COPY_SRC | COPY_DST`
/// usages so they can participate in multi-pass filter chains, scene compositing,
/// CPU uploads, and GPU-to-CPU readbacks.
pub struct RenderTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    unorm_view: wgpu::TextureView,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    label: String,
}

impl fmt::Debug for RenderTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderTarget")
            .field("label", &self.label)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

impl RenderTarget {
    /// Creates a new offscreen 2D render target with the requested dimensions and format.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0` or `height == 0`.
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        label: &str,
    ) -> GpuResult<Self> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidDimensions(width, height));
        }

        let (texture, view, unorm_view) =
            Self::create_texture_and_view(device, width, height, format, label);

        Ok(Self {
            texture,
            view,
            unorm_view,
            width,
            height,
            format,
            label: label.to_owned(),
        })
    }

    fn create_texture_and_view(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        label: &str,
    ) -> (wgpu::Texture, wgpu::TextureView, wgpu::TextureView) {
        let unorm_format = format.remove_srgb_suffix();
        let alt_formats = [unorm_format];
        let view_formats: &[wgpu::TextureFormat] = if unorm_format != format {
            &alt_formats
        } else {
            &[]
        };

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let unorm_view = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(unorm_format),
            ..wgpu::TextureViewDescriptor::default()
        });
        (texture, view, unorm_view)
    }

    /// Resizes the render target if either dimension changed.
    ///
    /// Returns `Ok(true)` if the underlying texture was recreated, or `Ok(false)` if the
    /// dimensions already matched and no GPU allocation occurred.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0` or `height == 0`.
    pub fn resize(&mut self, device: &wgpu::Device, width: u32, height: u32) -> GpuResult<bool> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidDimensions(width, height));
        }
        if self.width == width && self.height == height {
            return Ok(false);
        }

        let (texture, view, unorm_view) =
            Self::create_texture_and_view(device, width, height, self.format, &self.label);
        self.texture = texture;
        self.view = view;
        self.unorm_view = unorm_view;
        self.width = width;
        self.height = height;
        Ok(true)
    }

    /// Returns the width of the render target in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Returns the height of the render target in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns the `(width, height)` dimensions of the render target in pixels.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns the [`wgpu::TextureFormat`] of this render target.
    #[must_use]
    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// Returns a reference to the underlying [`wgpu::Texture`].
    #[must_use]
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// Returns a reference to the default [`wgpu::TextureView`] covering mip 0.
    #[must_use]
    pub fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    /// Returns a non-sRGB (`*Unorm`) [`wgpu::TextureView`] reinterpreting the exact same
    /// backing texture without hardware sRGB-to-linear decode on sample.
    ///
    /// UI renderers such as `egui_wgpu` expect raw sRGB-encoded `Rgba8Unorm` textures and
    /// apply gamma conversion in their own fragment shader; sampling this view prevents
    /// double-gamma darkening and oversaturation in the Studio preview.
    #[must_use]
    pub fn unorm_view(&self) -> &wgpu::TextureView {
        &self.unorm_view
    }

    /// Uploads tightly packed 8-bit RGBA pixel data (`width * height * 4` bytes) into this texture.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::Other`] if `rgba.len()` does not match `width * height * 4`, or
    /// [`GpuError::InvalidDimensions`] if byte-stride computation overflows.
    pub fn upload_rgba8(&self, queue: &wgpu::Queue, rgba: &[u8]) -> GpuResult<()> {
        let bytes_per_row = self
            .width
            .checked_mul(4)
            .ok_or(GpuError::InvalidDimensions(self.width, self.height))?;
        let expected_len = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(GpuError::InvalidDimensions(self.width, self.height))?;

        if rgba.len() != expected_len {
            return Err(GpuError::Other(format!(
                "RGBA8 upload size mismatch for {}x{} texture: expected {expected_len} bytes, got {}",
                self.width,
                self.height,
                rgba.len()
            )));
        }

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(self.height),
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );

        Ok(())
    }
}

/// Double-buffered GPU-to-CPU staging ring for texture readback.
///
/// Each slot holds a `MAP_READ | COPY_DST` buffer sized with rows padded up to
/// [`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`] (256 bytes). Alternating slots lets the
/// caller overlap GPU copies with CPU mapping across consecutive frames.
pub struct ReadbackRing {
    buffers: [wgpu::Buffer; READBACK_RING_SLOTS],
    width: u32,
    height: u32,
    bytes_per_pixel: u32,
    unpadded_bytes_per_row: u32,
    padded_bytes_per_row: u32,
    next_slot: usize,
}

impl fmt::Debug for ReadbackRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadbackRing")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes_per_pixel", &self.bytes_per_pixel)
            .field("unpadded_bytes_per_row", &self.unpadded_bytes_per_row)
            .field("padded_bytes_per_row", &self.padded_bytes_per_row)
            .field("next_slot", &self.next_slot)
            .finish_non_exhaustive()
    }
}

impl ReadbackRing {
    /// Allocates a double-buffered staging ring for textures of size `width`x`height`
    /// with `bytes_per_pixel` bytes per texel.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0`, `height == 0`, or the
    /// aligned row stride overflows, or [`GpuError::ReadbackFailed`] if `bytes_per_pixel == 0`.
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        bytes_per_pixel: u32,
    ) -> GpuResult<Self> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidDimensions(width, height));
        }
        if bytes_per_pixel == 0 {
            return Err(GpuError::ReadbackFailed(
                "bytes_per_pixel must be greater than zero".to_owned(),
            ));
        }

        let unpadded_bytes_per_row = width
            .checked_mul(bytes_per_pixel)
            .ok_or(GpuError::InvalidDimensions(width, height))?;
        let padded_bytes_per_row = align_bytes_per_row(unpadded_bytes_per_row)
            .ok_or(GpuError::InvalidDimensions(width, height))?;
        let buffer_size = u64::from(padded_bytes_per_row) * u64::from(height);

        let buffers = std::array::from_fn(|slot| {
            let label = format!("robs-gpu-readback-slot-{slot}");
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&label),
                size: buffer_size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });

        Ok(Self {
            buffers,
            width,
            height,
            bytes_per_pixel,
            unpadded_bytes_per_row,
            padded_bytes_per_row,
            next_slot: 0,
        })
    }

    /// Returns the 256-byte-aligned row stride in bytes used by the staging buffers.
    #[must_use]
    pub fn padded_bytes_per_row(&self) -> u32 {
        self.padded_bytes_per_row
    }

    /// Returns the unpadded row stride in bytes (`width * bytes_per_pixel`).
    #[must_use]
    pub fn unpadded_bytes_per_row(&self) -> u32 {
        self.unpadded_bytes_per_row
    }

    /// Returns the width in pixels configured for this readback ring.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Returns the height in pixels configured for this readback ring.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Encodes a copy from `texture` into the next staging buffer slot and advances the ring cursor.
    ///
    /// Returns the slot index that should later be passed to [`Self::read_slot_sync`] once
    /// the command buffer containing this copy has been submitted to the queue.
    pub fn encode_copy(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) -> usize {
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % READBACK_RING_SLOTS;

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffers[slot],
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_bytes_per_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );

        slot
    }

    /// Synchronously maps `slot`, polls `device` until ready, strips row padding, unmaps the
    /// staging buffer, and returns the tightly packed pixel bytes.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::ReadbackFailed`] if `slot` is out of range, polling fails,
    /// or buffer mapping fails.
    pub fn read_slot_sync(&self, device: &wgpu::Device, slot: usize) -> GpuResult<Vec<u8>> {
        let buffer = self.buffers.get(slot).ok_or_else(|| {
            GpuError::ReadbackFailed(format!(
                "readback slot index {slot} out of bounds (slots = {READBACK_RING_SLOTS})"
            ))
        })?;

        let slice = buffer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });

        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|err| GpuError::ReadbackFailed(format!("device poll failed: {err}")))?;

        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                return Err(GpuError::ReadbackFailed(format!(
                    "buffer map failed: {err}"
                )));
            }
            Err(err) => {
                return Err(GpuError::ReadbackFailed(format!(
                    "buffer map callback dropped before completion: {err}"
                )));
            }
        }

        let packed = {
            let mapped = slice.get_mapped_range().map_err(|err| {
                GpuError::ReadbackFailed(format!("failed to obtain mapped buffer view: {err}"))
            })?;
            strip_row_padding(
                &mapped,
                self.unpadded_bytes_per_row as usize,
                self.padded_bytes_per_row as usize,
                self.height as usize,
            )
        };
        buffer.unmap();

        Ok(packed)
    }
}

/// Non-blocking multi-buffered GPU-to-CPU staging ring for high-FPS recording readbacks.
///
/// Reuses 4 persistent `MAP_READ | COPY_DST` buffers and uses `wgpu::PollType::Poll` so the
/// UI and compositor thread never block waiting for PCIe transfers, sustaining up to 240 FPS
/// recording without stalling game capture or Studio preview rendering.
///
/// Supports arbitrary texel byte widths via [`Self::new_with_bpp`] (e.g. `bytes_per_pixel = 4`
/// for `RGBA8` textures or `bytes_per_pixel = 1` for packed `R8Unorm` `NV12` textures).
pub struct AsyncReadbackRing {
    slots: Vec<AsyncReadbackSlot>,
    in_flight: VecDeque<usize>,
    width: u32,
    height: u32,
    bytes_per_pixel: u32,
    unpadded_bytes_per_row: u32,
    padded_bytes_per_row: u32,
}

/// Number of persistent staging slots maintained inside [`AsyncReadbackRing`].
///
/// Eight slots provide ~33 ms of GPU-to-CPU pipeline headroom at 240 FPS so heavy 3D
/// games never cause staging-ring drops during brief GPU bursts.
const ASYNC_READBACK_SLOTS: usize = 8;

struct AsyncReadbackSlot {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
}

const SLOT_IDLE: u8 = 0;
const SLOT_PENDING: u8 = 1;
const SLOT_READY: u8 = 2;
const SLOT_FAILED: u8 = 3;

impl fmt::Debug for AsyncReadbackRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncReadbackRing")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes_per_pixel", &self.bytes_per_pixel)
            .field("slots", &self.slots.len())
            .field("in_flight", &self.in_flight.len())
            .finish_non_exhaustive()
    }
}

impl AsyncReadbackRing {
    /// Allocates a 4-slot persistent non-blocking readback ring for `width`x`height` RGBA8 textures.
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0`, `height == 0`, or stride overflows.
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> GpuResult<Self> {
        Self::new_with_bpp(device, width, height, 4)
    }

    /// Allocates a 4-slot persistent non-blocking readback ring for `width`x`height` textures
    /// with `bytes_per_pixel` bytes per texel (e.g. `4` for `RGBA8` or `1` for `R8Unorm` NV12).
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::InvalidDimensions`] if `width == 0`, `height == 0`, or stride overflows,
    /// or [`GpuError::ReadbackFailed`] if `bytes_per_pixel == 0`.
    pub fn new_with_bpp(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        bytes_per_pixel: u32,
    ) -> GpuResult<Self> {
        if width == 0 || height == 0 {
            return Err(GpuError::InvalidDimensions(width, height));
        }
        if bytes_per_pixel == 0 {
            return Err(GpuError::ReadbackFailed(
                "bytes_per_pixel must be greater than zero".to_owned(),
            ));
        }
        let unpadded_bytes_per_row = width
            .checked_mul(bytes_per_pixel)
            .ok_or(GpuError::InvalidDimensions(width, height))?;
        let padded_bytes_per_row = align_bytes_per_row(unpadded_bytes_per_row)
            .ok_or(GpuError::InvalidDimensions(width, height))?;
        let buffer_size = u64::from(padded_bytes_per_row) * u64::from(height);

        let mut slots = Vec::with_capacity(ASYNC_READBACK_SLOTS);
        for i in 0..ASYNC_READBACK_SLOTS {
            let label = format!("robs-gpu-async-readback-{i}");
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&label),
                size: buffer_size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            slots.push(AsyncReadbackSlot {
                buffer,
                state: Arc::new(AtomicU8::new(SLOT_IDLE)),
            });
        }

        Ok(Self {
            slots,
            in_flight: VecDeque::with_capacity(ASYNC_READBACK_SLOTS),
            width,
            height,
            bytes_per_pixel,
            unpadded_bytes_per_row,
            padded_bytes_per_row,
        })
    }

    /// Returns the configured `(width, height)` in pixels.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns the configured bytes per texel (e.g. `4` for RGBA8, `1` for `R8Unorm`).
    #[must_use]
    pub fn bytes_per_pixel(&self) -> u32 {
        self.bytes_per_pixel
    }

    /// Returns the unpadded row stride in bytes (`width * bytes_per_pixel`).
    #[must_use]
    pub fn unpadded_bytes_per_row(&self) -> u32 {
        self.unpadded_bytes_per_row
    }

    /// Returns the 256-byte-aligned row stride in bytes used by the staging buffers.
    #[must_use]
    pub fn padded_bytes_per_row(&self) -> u32 {
        self.padded_bytes_per_row
    }

    /// Drains all completed frames in FIFO submission order without blocking the GPU.
    pub fn try_drain_ready(&mut self, device: &wgpu::Device) -> Vec<Vec<u8>> {
        let mut empty_pool = Vec::new();
        self.try_drain_ready_with_pool(device, &mut empty_pool)
    }

    /// Drains all completed frames in FIFO submission order without blocking the GPU,
    /// popping pre-allocated destination buffers from `pool` when available so high-FPS
    /// recording sustains zero per-frame OS heap allocations.
    pub fn try_drain_ready_with_pool(
        &mut self,
        device: &wgpu::Device,
        pool: &mut Vec<Vec<u8>>,
    ) -> Vec<Vec<u8>> {
        let _ = device.poll(wgpu::PollType::Poll);
        let mut out = Vec::new();

        while let Some(&slot_idx) = self.in_flight.front() {
            let st = self.slots[slot_idx].state.load(Ordering::Acquire);
            match st {
                SLOT_READY => {
                    self.in_flight.pop_front();
                    let slot = &self.slots[slot_idx];
                    if let Ok(mapped) = slot.buffer.slice(..).get_mapped_range() {
                        let mut packed = pool.pop().unwrap_or_default();
                        strip_row_padding_into(
                            &mapped,
                            self.unpadded_bytes_per_row as usize,
                            self.padded_bytes_per_row as usize,
                            self.height as usize,
                            &mut packed,
                        );
                        out.push(packed);
                    }
                    slot.buffer.unmap();
                    slot.state.store(SLOT_IDLE, Ordering::Release);
                }
                SLOT_FAILED => {
                    self.in_flight.pop_front();
                    self.slots[slot_idx].state.store(SLOT_IDLE, Ordering::Release);
                }
                _ => break,
            }
        }

        out
    }

    /// Enqueues an asynchronous GPU texture copy into an idle staging slot without waiting.
    ///
    /// Returns `true` if a free slot was available and the copy was submitted, or `false` if
    /// all staging slots are currently in flight.
    pub fn try_enqueue(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
    ) -> bool {
        self.try_enqueue_after(device, queue, texture, |_| {})
    }

    /// Enqueues caller-provided GPU work (`before_copy`, e.g. a render pass populating `texture`)
    /// followed by a `copy_texture_to_buffer` into an idle staging slot in a single command
    /// submission without waiting.
    ///
    /// If all staging slots are currently in flight, `before_copy` is NOT invoked and `false`
    /// is returned so no unnecessary GPU work is scheduled.
    pub fn try_enqueue_after<F>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        before_copy: F,
    ) -> bool
    where
        F: FnOnce(&mut wgpu::CommandEncoder),
    {
        let Some(slot_idx) = self
            .slots
            .iter()
            .position(|s| s.state.load(Ordering::Acquire) == SLOT_IDLE)
        else {
            return false;
        };

        let slot = &self.slots[slot_idx];
        slot.state.store(SLOT_PENDING, Ordering::Release);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("robs-gpu-async-readback-copy"),
        });
        before_copy(&mut encoder);
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &slot.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_bytes_per_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(std::iter::once(encoder.finish()));

        let state_flag = Arc::clone(&slot.state);
        slot.buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            state_flag.store(
                if res.is_ok() { SLOT_READY } else { SLOT_FAILED },
                Ordering::Release,
            );
        });
        self.in_flight.push_back(slot_idx);
        true
    }
}

/// Non-blocking persistent ring of `MAP_READ | COPY_DST` staging buffers for tightly packed
/// GPU compute-buffer readbacks (e.g. compute-shader NV12) with zero row-alignment padding
/// and support for recording into an existing [`wgpu::CommandEncoder`] so compositing and
/// readback share a single `queue.submit()`.
pub struct AsyncBufferReadbackRing {
    slots: Vec<AsyncReadbackSlot>,
    in_flight: VecDeque<usize>,
    byte_size: usize,
}

impl AsyncBufferReadbackRing {
    /// Creates an 8-slot non-blocking buffer readback ring of exact size `byte_size` (must be
    /// non-zero and a multiple of 4 bytes).
    ///
    /// # Errors
    ///
    /// Returns [`GpuError::ReadbackFailed`] if `byte_size == 0` or not 4-byte aligned.
    pub fn new(device: &wgpu::Device, byte_size: usize) -> GpuResult<Self> {
        if byte_size == 0 || !byte_size.is_multiple_of(4) {
            return Err(GpuError::ReadbackFailed(format!(
                "buffer readback size must be non-zero and 4-byte aligned, got {byte_size}"
            )));
        }

        let mut slots = Vec::with_capacity(ASYNC_READBACK_SLOTS);
        for i in 0..ASYNC_READBACK_SLOTS {
            let label = format!("robs-gpu-async-buf-readback-{i}");
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&label),
                size: byte_size as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            slots.push(AsyncReadbackSlot {
                buffer,
                state: Arc::new(AtomicU8::new(SLOT_IDLE)),
            });
        }

        Ok(Self {
            slots,
            in_flight: VecDeque::with_capacity(ASYNC_READBACK_SLOTS),
            byte_size,
        })
    }

    /// Returns the exact tightly packed payload size in bytes.
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.byte_size
    }

    /// Drains all completed tightly packed frames in FIFO order using a single bulk `memcpy`,
    /// reusing pre-allocated buffers from `pool`.
    pub fn try_drain_ready_with_pool(
        &mut self,
        device: &wgpu::Device,
        pool: &mut Vec<Vec<u8>>,
    ) -> Vec<Vec<u8>> {
        let _ = device.poll(wgpu::PollType::Poll);
        let mut out = Vec::new();

        while let Some(&slot_idx) = self.in_flight.front() {
            let st = self.slots[slot_idx].state.load(Ordering::Acquire);
            match st {
                SLOT_READY => {
                    self.in_flight.pop_front();
                    let slot = &self.slots[slot_idx];
                    if let Ok(mapped) = slot.buffer.slice(..).get_mapped_range() {
                        let mut packed = pool.pop().unwrap_or_default();
                        if packed.len() == self.byte_size {
                            packed.copy_from_slice(&mapped[..self.byte_size]);
                        } else {
                            packed.clear();
                            packed.reserve(self.byte_size);
                            packed.extend_from_slice(&mapped[..self.byte_size]);
                        }
                        out.push(packed);
                    }
                    slot.buffer.unmap();
                    slot.state.store(SLOT_IDLE, Ordering::Release);
                }
                SLOT_FAILED => {
                    self.in_flight.pop_front();
                    self.slots[slot_idx].state.store(SLOT_IDLE, Ordering::Release);
                }
                _ => break,
            }
        }

        out
    }

    /// Reserves an idle staging slot, invokes `before_copy(encoder)` (e.g. NV12 compute dispatch),
    /// and records `copy_buffer_to_buffer` into `encoder`. Call [`Self::finish_enqueue`] right
    /// after `queue.submit()` to schedule the non-blocking `map_async`.
    pub fn try_record_into_encoder<F>(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        src_buffer: &wgpu::Buffer,
        before_copy: F,
    ) -> Option<usize>
    where
        F: FnOnce(&mut wgpu::CommandEncoder),
    {
        let slot_idx = self
            .slots
            .iter()
            .position(|s| s.state.load(Ordering::Acquire) == SLOT_IDLE)?;
        let slot = &self.slots[slot_idx];
        slot.state.store(SLOT_PENDING, Ordering::Release);

        before_copy(encoder);
        encoder.copy_buffer_to_buffer(src_buffer, 0, &slot.buffer, 0, self.byte_size as u64);
        Some(slot_idx)
    }

    /// Arms `map_async` for a slot recorded via [`Self::try_record_into_encoder`] immediately
    /// after the encoder has been submitted to `queue`.
    pub fn finish_enqueue(&mut self, slot_idx: usize) {
        let slot = &self.slots[slot_idx];
        let state_flag = Arc::clone(&slot.state);
        slot.buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            state_flag.store(
                if res.is_ok() { SLOT_READY } else { SLOT_FAILED },
                Ordering::Release,
            );
        });
        self.in_flight.push_back(slot_idx);
    }
}

/// Synchronously reads back an 8-bit 4-channel [`RenderTarget`] into a tightly packed
/// `Vec<u8>` of length `width * height * 4`.
///
/// This convenience helper allocates a one-shot [`ReadbackRing`]; for per-frame streaming
/// readbacks prefer reusing a persistent [`ReadbackRing`] across frames.
///
/// # Errors
///
/// Returns [`GpuError::ReadbackFailed`] if the target format is not 4 bytes per pixel
/// or if GPU readback fails.
pub fn readback_texture_rgba8(ctx: &GpuContext, target: &RenderTarget) -> GpuResult<Vec<u8>> {
    if target.format().block_copy_size(None) != Some(4) {
        return Err(GpuError::ReadbackFailed(format!(
            "readback_texture_rgba8 requires a 4-byte-per-pixel format, got {:?}",
            target.format()
        )));
    }

    let mut ring = ReadbackRing::new(ctx.device(), target.width(), target.height(), 4)?;
    let mut encoder = ctx
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("robs-gpu-readback-encoder"),
        });
    let slot = ring.encode_copy(&mut encoder, target.texture());
    ctx.queue().submit(std::iter::once(encoder.finish()));
    ring.read_slot_sync(ctx.device(), slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_bytes_per_row_math() {
        assert_eq!(align_bytes_per_row(0), Some(0));
        assert_eq!(align_bytes_per_row(1), Some(256));
        assert_eq!(align_bytes_per_row(4), Some(256));
        assert_eq!(align_bytes_per_row(255), Some(256));
        assert_eq!(align_bytes_per_row(256), Some(256));
        assert_eq!(align_bytes_per_row(257), Some(512));
        assert_eq!(align_bytes_per_row(1920 * 4), Some(7680)); // 7680 = 30 * 256
        assert_eq!(align_bytes_per_row(1366 * 4), Some(5632)); // 5464 -> 22 * 256 = 5632
        assert_eq!(align_bytes_per_row(u32::MAX), None);
    }

    #[test]
    fn strip_row_padding_packed_and_padded() {
        // Already aligned: 2 rows of 4 bytes with stride 4.
        let tightly_packed = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(strip_row_padding(&tightly_packed, 4, 4, 2), tightly_packed);

        // Padded: 3 rows of 3 bytes with stride 8.
        let mut padded = vec![0xAAu8; 3 * 8];
        padded[0..3].copy_from_slice(&[10, 11, 12]);
        padded[8..11].copy_from_slice(&[20, 21, 22]);
        padded[16..19].copy_from_slice(&[30, 31, 32]);

        let stripped = strip_row_padding(&padded, 3, 8, 3);
        assert_eq!(stripped, vec![10, 11, 12, 20, 21, 22, 30, 31, 32]);
    }

    #[test]
    fn render_target_validation_and_resize() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");

        assert!(matches!(
            RenderTarget::new(ctx.device(), 0, 16, DEFAULT_TARGET_FORMAT, "bad"),
            Err(GpuError::InvalidDimensions(0, 16))
        ));
        assert!(matches!(
            RenderTarget::new(ctx.device(), 16, 0, DEFAULT_TARGET_FORMAT, "bad"),
            Err(GpuError::InvalidDimensions(16, 0))
        ));

        let mut rt =
            RenderTarget::new(ctx.device(), 17, 9, DEFAULT_TARGET_FORMAT, "test-rt").unwrap();
        assert_eq!(rt.width(), 17);
        assert_eq!(rt.height(), 9);
        assert_eq!(rt.size(), (17, 9));
        assert_eq!(rt.format(), DEFAULT_TARGET_FORMAT);

        // Same size does not recreate.
        assert!(!rt.resize(ctx.device(), 17, 9).unwrap());
        // Zero size fails without mutating existing dimensions.
        assert!(matches!(
            rt.resize(ctx.device(), 0, 9),
            Err(GpuError::InvalidDimensions(0, 9))
        ));
        assert_eq!(rt.size(), (17, 9));

        // Different size recreates.
        assert!(rt.resize(ctx.device(), 32, 24).unwrap());
        assert_eq!(rt.size(), (32, 24));

        // Wrong upload buffer length is rejected.
        assert!(rt.upload_rgba8(ctx.queue(), &[0u8; 16]).is_err());
    }

    #[test]
    fn headless_upload_and_readback_roundtrip_unaligned_and_double_buffered() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");

        // Deliberately pick a width whose byte stride (13 * 4 = 52) is NOT a multiple of 256.
        let width = 13u32;
        let height = 7u32;
        let target = RenderTarget::new(
            ctx.device(),
            width,
            height,
            wgpu::TextureFormat::Rgba8Unorm,
            "roundtrip-target",
        )
        .expect("create render target");

        let mut pixels_a = Vec::with_capacity((width * height * 4) as usize);
        let mut pixels_b = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                pixels_a.extend_from_slice(&[
                    (x * 17) as u8,
                    (y * 31) as u8,
                    ((x + y) * 11) as u8,
                    255,
                ]);
                pixels_b.extend_from_slice(&[
                    255 - (x * 13) as u8,
                    (y * 23) as u8,
                    (x ^ y) as u8,
                    128,
                ]);
            }
        }

        // 1. One-shot helper round-trip.
        target
            .upload_rgba8(ctx.queue(), &pixels_a)
            .expect("upload frame A");
        let read_a = readback_texture_rgba8(&ctx, &target).expect("readback frame A");
        assert_eq!(read_a, pixels_a);

        // 2. Persistent double-buffered ReadbackRing cycling both slots (0 and 1).
        let mut ring = ReadbackRing::new(ctx.device(), width, height, 4).expect("create ring");
        assert_eq!(ring.unpadded_bytes_per_row(), width * 4);
        assert_eq!(ring.padded_bytes_per_row(), 256);

        let mut encoder0 = ctx
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let slot0 = ring.encode_copy(&mut encoder0, target.texture());
        assert_eq!(slot0, 0);
        ctx.queue().submit(std::iter::once(encoder0.finish()));
        let slot0_bytes = ring
            .read_slot_sync(ctx.device(), slot0)
            .expect("read slot 0");
        assert_eq!(slot0_bytes, pixels_a);

        target
            .upload_rgba8(ctx.queue(), &pixels_b)
            .expect("upload frame B");
        let mut encoder1 = ctx
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let slot1 = ring.encode_copy(&mut encoder1, target.texture());
        assert_eq!(slot1, 1);
        ctx.queue().submit(std::iter::once(encoder1.finish()));
        let slot1_bytes = ring
            .read_slot_sync(ctx.device(), slot1)
            .expect("read slot 1");
        assert_eq!(slot1_bytes, pixels_b);

        // Out-of-bounds slot returns ReadbackFailed.
        assert!(matches!(
            ring.read_slot_sync(ctx.device(), 2),
            Err(GpuError::ReadbackFailed(_))
        ));
    }

    #[test]
    fn async_readback_ring_r8unorm_bpp1_and_validation() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");

        assert!(matches!(
            AsyncReadbackRing::new_with_bpp(ctx.device(), 0, 16, 1),
            Err(GpuError::InvalidDimensions(0, 16))
        ));
        assert!(matches!(
            AsyncReadbackRing::new_with_bpp(ctx.device(), 16, 0, 1),
            Err(GpuError::InvalidDimensions(16, 0))
        ));
        assert!(matches!(
            AsyncReadbackRing::new_with_bpp(ctx.device(), 16, 16, 0),
            Err(GpuError::ReadbackFailed(_))
        ));

        // 1920x1620 R8Unorm NV12 dimensions: unpadded = 1920, padded = 2048 (8 * 256).
        let ring_1080 = AsyncReadbackRing::new_with_bpp(ctx.device(), 1920, 1620, 1)
            .expect("create 1080p NV12 ring");
        assert_eq!(ring_1080.size(), (1920, 1620));
        assert_eq!(ring_1080.bytes_per_pixel(), 1);
        assert_eq!(ring_1080.unpadded_bytes_per_row(), 1920);
        assert_eq!(ring_1080.padded_bytes_per_row(), 2048);

        // Non-256-aligned R8Unorm texture round-trip through AsyncReadbackRing.
        let w = 20u32;
        let h = 12u32;
        let tex = RenderTarget::new(
            ctx.device(),
            w,
            h,
            wgpu::TextureFormat::R8Unorm,
            "r8-async-test",
        )
        .expect("create r8 target");
        let expected: Vec<u8> = (0..(w * h)).map(|i| ((i * 37 + 11) % 251) as u8).collect();
        ctx.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: tex.texture(),
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &expected,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );

        let mut ring = AsyncReadbackRing::new_with_bpp(ctx.device(), w, h, 1).expect("r8 ring");
        assert!(ring.try_enqueue(ctx.device(), ctx.queue(), tex.texture()));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut drained = Vec::new();
        while drained.is_empty() && std::time::Instant::now() < deadline {
            drained = ring.try_drain_ready(ctx.device());
            if drained.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0], expected);
    }

    #[test]
    fn readback_ring_validation() {
        let ctx = GpuContext::new_headless().expect("headless GPU context");

        assert!(matches!(
            ReadbackRing::new(ctx.device(), 0, 10, 4),
            Err(GpuError::InvalidDimensions(0, 10))
        ));
        assert!(matches!(
            ReadbackRing::new(ctx.device(), 10, 0, 4),
            Err(GpuError::InvalidDimensions(10, 0))
        ));
        assert!(matches!(
            ReadbackRing::new(ctx.device(), 10, 10, 0),
            Err(GpuError::ReadbackFailed(_))
        ));
    }
}
