use std::collections::{HashMap, HashSet};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::Context;
use ash::vk;
use log::{debug, error, info, warn};
use lumalla_seat::SeatState;
use lumalla_shared::{
    BufferTransform, CapturedImage, DisplayHost, DmabufReleaseSchedule, DrmDeviceState, EventLoop,
    Guide, Output, OutputConfig, PresentationNotify, PrimaryGeometryEffect, PrimaryOutputMode,
    RenderSink, SurfaceSubmit, SurfaceSubmitRole, View, view_at_source,
};
use stumpalo::Arena;

pub mod drm;
pub mod gpu_error;
pub mod vulkan;

mod bitmap_font;
mod default_cursor;
mod output;
mod present_control;
mod scanout_pool;
mod scene_backing;
pub mod scheduler;

pub use crate::gpu_error::{
    PresentFailureClass, PresentGuard, PresentHaltReason, classify_gpu_error,
    device_lost_backoff, is_unrecoverable_present_error,
};

use crate::drm::{
    CompletedPageFlip, ConnectedOutput, DrmDevices, DrmDispatchResult, FlipEventQueue, ModeBlob,
    atomic_disable_output, atomic_modeset, atomic_page_flip, atomic_set_cursor_plane,
    atomic_set_plane_fb, dispatch_drm_events, probe_device_topology, resolve_connected_output,
};
use crate::output::{
    DrmDeviceTopology, DrmPlaneInfo, HW_CURSOR_MAX_SIZE, OutputId, OutputPresentControl,
    OutputState, PhysicalOutput, PlaneGeometry,
};
use crate::present_control::NamedFlipDispatchOutcome;
pub use crate::present_control::{
    CompletedFlipEffect, FlipSideEffects, PRESENT_WAKE_TOKEN_BASE, PRESENT_WAKE_TOKEN_COUNT,
    PresentTickResult, is_present_wake_token,
};
use crate::scanout_pool::{NO_CONTENT_OWNER, ScanoutBuffer, ScanoutBufferPool, scanout_buffer_age};
use crate::scene_backing::DamageRect;
pub use crate::scene_backing::{
    CompositeMode, DamageRect as OutputDamageRect, UploadRect, buffer_damage_to_upload_rect,
    clip_buffer_damage_list, clip_damage_list, cursor_damage_rects, cursor_damage_rects_default,
    expand_damage_for_buffer_age, prepare_gpu_composite, rect_union, union_damage_rects,
    upload_rect_covers_most,
};
pub use crate::scheduler::{FrameTimings, RenderScheduler};
use crate::vulkan::{
    DRM_FORMAT_ARGB8888, DmaBufImage, Framebuffer, GpuCompositor, GpuWorkBatch,
    SurfaceTextureCache, VulkanContext, blit_image_region, clear_dma_image_color,
    composite_layers_to_image, composite_to_scanout, download_bgra_region, map_rect_through_view,
    overlay_cursor_on_image, upload_bgra_to_image, vulkan_to_drm_fourcc,
};

struct GpuRenderResources {
    compositor: Option<GpuCompositor>,
    surface_textures: SurfaceTextureCache,
    guide_labels: crate::bitmap_font::GuideLabelCache,
}

impl GpuRenderResources {
    fn new() -> Self {
        Self {
            compositor: None,
            surface_textures: SurfaceTextureCache::new(),
            guide_labels: crate::bitmap_font::GuideLabelCache::new(),
        }
    }

    /// Tear down GPU compositor state and free texture memory into `vulkan`'s allocator.
    fn clear(&mut self, vulkan: Option<&mut VulkanContext>) {
        match (vulkan, self.compositor.take()) {
            (Some(vulkan), Some(compositor)) => {
                let (device, allocator) = vulkan.device_and_allocator_mut();
                let _ = self.surface_textures.destroy_all(
                    device,
                    &compositor.descriptor_pool,
                    allocator,
                );
                drop(compositor);
            }
            (Some(vulkan), None) => {
                self.surface_textures
                    .abandon_all(vulkan.memory_allocator_mut());
            }
            (None, compositor) => {
                drop(compositor);
                self.surface_textures.clear();
                self.surface_textures.forget_retired();
            }
        }
        self.guide_labels.clear();
    }

    fn ensure_compositor(&mut self, vulkan: &mut VulkanContext) -> anyhow::Result<()> {
        if self.compositor.is_some() {
            return Ok(());
        }
        vulkan.ensure_scanout_render_pass()?;
        let render_pass = vulkan.scanout_render_pass()?;
        self.compositor = Some(GpuCompositor::new(vulkan.device(), render_pass)?);
        Ok(())
    }
}

/// Default clear color for enabled outputs (teal).
pub const SOLID_CLEAR_COLOR: [f32; 4] = [0.0, 0.55, 0.65, 1.0];
const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;

fn is_drm_permission_denied(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::PermissionDenied)
            || cause.to_string().contains("Permission denied")
    })
}

fn is_drm_busy(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::WouldBlock)
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| io_err.raw_os_error() == Some(libc::EBUSY))
    })
}

/// Outcome of a present or page-flip dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentStatus {
    /// No page-flips are currently in flight.
    pub idle: bool,
}

/// Outcome of a scheduled present pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentOutcome {
    /// Whether GPU/DRM work was submitted this call.
    pub presented: bool,
    pub status: PresentStatus,
    pub timings: Option<FrameTimings>,
}

/// Page-flip events drained from DRM fds.
#[derive(Debug, Clone)]
pub struct FlipDispatchOutcome {
    pub status: PresentStatus,
    pub completed: Vec<CompletedPageFlip>,
}

/// Client DMA-BUF attachment for zero-copy GPU import.
#[derive(Debug)]
pub struct DmabufAttachment {
    pub buffer_id: u32,
    pub fd: OwnedFd,
    pub drm_fourcc: u32,
    pub offset: u32,
    pub modifier: u64,
}

#[derive(Debug)]
pub struct SurfaceFrame {
    pub owner_id: u32,
    pub surface_id: u32,
    pub buffer_id: u32,
    pub pixels: Rc<Vec<u8>>,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: u32,
    pub x: i32,
    pub y: i32,
    pub buffer_scale: i32,
    pub buffer_transform: u32,
    /// Destination size in surface-local coordinates (after viewport).
    pub surface_width: i32,
    pub surface_height: i32,
    /// Source crop in post-scale surface coordinates, if set.
    pub viewport_src: Option<(f32, f32, f32, f32)>,
    pub dmabuf: Option<DmabufAttachment>,
    /// Output-space region updated by this commit.
    pub damage: Option<DamageRect>,
    /// Buffer-space region updated by this commit.
    pub buffer_damage: Option<DamageRect>,
    /// When true, the entire output backing must be recomposited.
    pub full_surface: bool,
}

impl SurfaceFrame {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.width > 0 && self.height > 0,
            "Surface frame dimensions must be non-zero"
        );
        let row_bytes = self
            .width
            .checked_mul(4)
            .context("Surface frame width overflows")?;
        anyhow::ensure!(
            self.stride >= row_bytes,
            "Surface frame stride is smaller than one row"
        );
        if self.dmabuf.is_none() {
            let required = self
                .stride
                .checked_mul(self.height)
                .context("Surface frame size overflows")?;
            anyhow::ensure!(
                self.pixels.len() >= required,
                "Surface frame pixel data is truncated"
            );
        }
        anyhow::ensure!(
            matches!(self.format, WL_SHM_FORMAT_ARGB8888 | WL_SHM_FORMAT_XRGB8888),
            "Unsupported Wayland SHM format {:#x}",
            self.format
        );
        anyhow::ensure!(
            BufferTransform::from_raw(self.buffer_transform).is_some(),
            "Unsupported buffer transform {}",
            self.buffer_transform
        );
        Ok(())
    }
}

#[derive(Debug)]
pub struct CursorFrame {
    pub owner_id: u32,
    pub surface_id: u32,
    pub buffer_id: u32,
    pub pixels: Rc<Vec<u8>>,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub buffer_scale: i32,
    pub buffer_transform: u32,
    pub dmabuf: Option<DmabufAttachment>,
}

/// What to composite for the pointer image.
#[derive(Debug)]
pub enum CursorState {
    /// Compositor theme / built-in default cursor.
    Default,
    /// Client explicitly hid the cursor; draw nothing.
    Hidden,
    /// Client-provided cursor buffer.
    Client(CursorFrame),
}

impl CursorState {
    pub fn as_client(&self) -> Option<&CursorFrame> {
        match self {
            Self::Client(frame) => Some(frame),
            Self::Default | Self::Hidden => None,
        }
    }

    pub fn as_client_mut(&mut self) -> Option<&mut CursorFrame> {
        match self {
            Self::Client(frame) => Some(frame),
            Self::Default | Self::Hidden => None,
        }
    }

    pub fn surface_key(&self) -> Option<(u32, u32)> {
        self.as_client()
            .map(|cursor| (cursor.owner_id, cursor.surface_id))
    }

    pub fn draw_ref(&self) -> CursorDraw<'_> {
        match self {
            Self::Default => CursorDraw::Default,
            Self::Hidden => CursorDraw::Hidden,
            Self::Client(frame) => CursorDraw::Client(frame),
        }
    }
}

/// Borrowed cursor draw intent passed into compositors.
#[derive(Debug, Clone, Copy)]
pub enum CursorDraw<'a> {
    Default,
    Hidden,
    Client(&'a CursorFrame),
}

impl CursorFrame {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.width > 0 && self.height > 0,
            "Cursor frame dimensions must be non-zero"
        );
        let row_bytes = self
            .width
            .checked_mul(4)
            .context("Cursor frame width overflows")?;
        anyhow::ensure!(
            self.stride >= row_bytes,
            "Cursor frame stride is smaller than one row"
        );
        if self.dmabuf.is_none() {
            let required = self
                .stride
                .checked_mul(self.height)
                .context("Cursor frame size overflows")?;
            anyhow::ensure!(
                self.pixels.len() >= required,
                "Cursor frame pixel data is truncated"
            );
        }
        anyhow::ensure!(
            matches!(self.format, WL_SHM_FORMAT_ARGB8888 | WL_SHM_FORMAT_XRGB8888),
            "Unsupported cursor SHM format {:#x}",
            self.format
        );
        anyhow::ensure!(
            BufferTransform::from_raw(self.buffer_transform).is_some(),
            "Unsupported cursor buffer transform {}",
            self.buffer_transform
        );
        Ok(())
    }
}

/// Config-created output that presents without KMS export/modeset.
#[derive(Debug, Clone)]
struct VirtualOutput {
    name: String,
    width: u32,
    height: u32,
    refresh_mhz: i32,
}

pub struct RendererState {
    // Drop order (declaration order): Vulkan-dependent resources first, then
    // vulkan, then DRM. Fields are dropped first-to-last.
    /// Per-output plane pipelines + present pacing.
    outputs: HashMap<String, OutputState>,
    /// PipeWire DMA-BUF capture buffers keyed by stream id.
    screencast_buffers: HashMap<u32, Vec<ScreencastDmaSlot>>,
    gpu: GpuRenderResources,
    scanout_pool: ScanoutBufferPool,
    vulkan: Option<VulkanContext>,
    /// CRTC/plane inventory per open DRM card.
    topologies: HashMap<PathBuf, DrmDeviceTopology>,
    drm_devices: DrmDevices,
    /// Configured render device (`None` = auto).
    render_device: Option<PathBuf>,
    /// Per-connector overrides; missing names use defaults (enabled if connected).
    output_configs: HashMap<String, OutputConfig>,
    /// Virtual outputs registered from config (`add_output` with `virtual = true`).
    virtual_outputs: HashMap<String, VirtualOutput>,
    /// Views keyed by output name; empty means the output presents clear color only.
    output_views: HashMap<String, Vec<View>>,
    /// Compositor-drawn guides (scene space), back-to-front within each layer.
    guides: Vec<Guide>,
    next_present_wake_token: u64,
    free_present_wake_tokens: Vec<u64>,
    /// Last allocated [`OutputState::content_owner`].
    last_output_content_owner: u64,
    /// Cached modeset-resolved present targets; invalidated on hotplug/config.
    cached_present_targets: Option<Vec<PresentTarget>>,
    /// Heap-stable queue pointer passed to DRM as page-flip `user_data`.
    flip_events: Box<FlipEventQueue>,
    /// Mapped surfaces in paint order (back to front).
    surface_frames: HashMap<(u32, u32), SurfaceFrame>,
    surface_order: Vec<(u32, u32)>,
    /// Desktop surfaces that paint above layer-shell top/overlay.
    cover_surface_keys: HashSet<(u32, u32)>,
    /// Per-output layer-shell scene: `(owner, surface, x, y, band)` in output-local space.
    /// Band: 0=background, 1=bottom, 2=top, 3=overlay.
    output_layer_scenes: HashMap<String, Vec<(u32, u32, i32, i32, u8)>>,
    /// Keys that belong to layer-shell scenes (excluded from desktop `surface_order` draws).
    layer_surface_keys: HashSet<(u32, u32)>,
    cursor_state: CursorState,
    pointer_x: i32,
    pointer_y: i32,
    scene_dirty: bool,
    pending_damage: Vec<DamageRect>,
    pending_surface_buffer_damage: HashMap<(u32, u32), DamageRect>,
    pending_full_redraw: bool,
    pending_pointer_damage: bool,
    dirty_surface_keys: HashSet<(u32, u32)>,
    cursor_buffer_dirty: bool,
    /// Running, session-denied halt, or device-lost recovery with backoff.
    present_guard: PresentGuard,
    /// Consecutive transient present failures (reset on success); used to rate-limit logs.
    transient_present_failures: u32,
    /// Bumped when captured scene content may have changed (windows, cursor, guides…).
    screencast_content_serial: u64,
    /// DMA-BUF `wl_buffer.release` deferred until texture submit epochs complete.
    pending_dmabuf_releases: Vec<PendingDmabufRelease>,
}

/// Protocol release waiting for GPU work that may still sample a DMA-BUF.
struct PendingDmabufRelease {
    owner_id: u32,
    buffer_id: u32,
    blocked_by: HashSet<u64>,
}

/// DMA-BUF handle handed to the PipeWire thread for one capture slot.
#[derive(Debug)]
pub struct ScreencastDmaExport {
    /// Index into the stream's buffer pool.
    pub index: usize,
    /// Duplicated DMA-BUF fd (PipeWire owns this clone).
    pub fd: OwnedFd,
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// Byte offset into the DMA-BUF.
    pub offset: u32,
    /// Plane 0 byte size (may exceed stride×height for tiled modifiers).
    pub size: u32,
    /// DRM format modifier.
    pub modifier: u64,
}

/// Screencast capture slot. [`Drop`] destroys Vulkan objects in a safe order via
/// [`ManuallyDrop`] (pending GPU work → framebuffer → image → export fd).
struct ScreencastDmaSlot {
    image: ManuallyDrop<DmaBufImage>,
    framebuffer: ManuallyDrop<Framebuffer>,
    /// Original export fd kept alive for the image memory.
    _export_fd: ManuallyDrop<OwnedFd>,
    in_use: bool,
    /// True until the first GPU fill (layout still UNDEFINED).
    fresh: bool,
    /// In-flight GPU fill; must complete before PipeWire queues the buffer.
    gpu_pending: ManuallyDrop<Option<crate::vulkan::PendingGpuSubmit>>,
    /// Content serial last written into this slot (for unchanged-frame skip).
    content_serial: Option<u64>,
}

impl Drop for ScreencastDmaSlot {
    fn drop(&mut self) {
        // SAFETY: each ManuallyDrop field is dropped exactly once here.
        // Order: finish GPU work, then FB (references image view), then image, then fd.
        unsafe {
            ManuallyDrop::drop(&mut self.gpu_pending);
            ManuallyDrop::drop(&mut self.framebuffer);
            ManuallyDrop::drop(&mut self.image);
            ManuallyDrop::drop(&mut self._export_fd);
        }
    }
}

fn dup_owned_fd(fd: RawFd) -> anyhow::Result<OwnedFd> {
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    anyhow::ensure!(
        dup >= 0,
        "F_DUPFD_CLOEXEC failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

impl RendererState {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            outputs: HashMap::new(),
            screencast_buffers: HashMap::new(),
            gpu: GpuRenderResources::new(),
            scanout_pool: ScanoutBufferPool::new(),
            vulkan: None,
            topologies: HashMap::new(),
            drm_devices: DrmDevices::new()?,
            render_device: None,
            output_configs: HashMap::new(),
            virtual_outputs: HashMap::new(),
            output_views: HashMap::new(),
            guides: Vec::new(),
            next_present_wake_token: 0,
            free_present_wake_tokens: Vec::new(),
            last_output_content_owner: NO_CONTENT_OWNER,
            cached_present_targets: None,
            flip_events: Box::new(FlipEventQueue::new()),
            surface_frames: HashMap::new(),
            surface_order: Vec::new(),
            cover_surface_keys: HashSet::new(),
            output_layer_scenes: HashMap::new(),
            layer_surface_keys: HashSet::new(),
            cursor_state: CursorState::Default,
            pointer_x: 0,
            pointer_y: 0,
            scene_dirty: false,
            pending_damage: Vec::new(),
            pending_surface_buffer_damage: HashMap::new(),
            pending_full_redraw: false,
            pending_pointer_damage: false,
            dirty_surface_keys: HashSet::new(),
            cursor_buffer_dirty: false,
            present_guard: PresentGuard::Running,
            transient_present_failures: 0,
            screencast_content_serial: 1,
            pending_dmabuf_releases: Vec::new(),
        })
    }

    /// Notify display of any DMA-BUF releases whose GPU barriers cleared.
    pub(crate) fn flush_dmabuf_release_notifications(
        &mut self,
        notify: &mut dyn PresentationNotify,
    ) {
        let ready = self.take_ready_dmabuf_releases();
        if !ready.is_empty() {
            notify.dmabuf_buffers_ready_for_release(&ready);
        }
    }

    fn schedule_dmabuf_release_inner(
        &mut self,
        owner_id: u32,
        buffer_id: u32,
    ) -> DmabufReleaseSchedule {
        let blocked_by = self.gpu.surface_textures.snapshot_in_flight_epochs();
        if let Some(existing) = self
            .pending_dmabuf_releases
            .iter_mut()
            .find(|pending| pending.owner_id == owner_id && pending.buffer_id == buffer_id)
        {
            existing.blocked_by.extend(blocked_by);
            if self
                .gpu
                .surface_textures
                .epochs_complete(&existing.blocked_by)
            {
                self.pending_dmabuf_releases.retain(|pending| {
                    pending.owner_id != owner_id || pending.buffer_id != buffer_id
                });
                return DmabufReleaseSchedule::ReadyNow;
            }
            return DmabufReleaseSchedule::Deferred;
        }
        if blocked_by.is_empty() {
            return DmabufReleaseSchedule::ReadyNow;
        }
        self.pending_dmabuf_releases.push(PendingDmabufRelease {
            owner_id,
            buffer_id,
            blocked_by,
        });
        DmabufReleaseSchedule::Deferred
    }

    fn cancel_dmabuf_release_inner(&mut self, owner_id: u32, buffer_id: u32) {
        self.pending_dmabuf_releases
            .retain(|pending| pending.owner_id != owner_id || pending.buffer_id != buffer_id);
    }

    fn cancel_dmabuf_releases_for_owner(&mut self, owner_id: u32) {
        self.pending_dmabuf_releases
            .retain(|pending| pending.owner_id != owner_id);
    }

    fn take_ready_dmabuf_releases_inner(&mut self) -> Vec<(u32, u32)> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.pending_dmabuf_releases.len() {
            if self
                .gpu
                .surface_textures
                .epochs_complete(&self.pending_dmabuf_releases[i].blocked_by)
            {
                let pending = self.pending_dmabuf_releases.swap_remove(i);
                ready.push((pending.owner_id, pending.buffer_id));
            } else {
                i += 1;
            }
        }
        ready
    }

    fn invalidate_surface_textures(&mut self) {
        if let Err(err) = self.wait_all_pending_gpu() {
            warn!("Failed waiting for GPU work before invalidating textures: {err:#}");
            if classify_gpu_error(&err) == PresentFailureClass::DeviceLost {
                self.begin_device_lost_recovery(&err, None);
                return;
            }
        }
        self.gpu.clear(self.vulkan.as_mut());
        self.pending_damage.clear();
        self.pending_surface_buffer_damage.clear();
        self.pending_full_redraw = true;
        self.pending_pointer_damage = false;
        self.dirty_surface_keys.clear();
        self.cursor_buffer_dirty = false;
    }

    /// Wait for every in-flight scanout/screencast GPU submit, then free retired textures.
    fn wait_all_pending_gpu(&mut self) -> anyhow::Result<()> {
        let mut pending = Vec::new();
        for output in self.outputs.values_mut() {
            if let Some(planes) = output.planes.as_mut() {
                for pipe in std::iter::once(&mut planes.primary)
                    .chain(planes.cursor.iter_mut())
                    .chain(planes.overlays.iter_mut())
                {
                    for slot in [&mut pipe.current, &mut pipe.pending, &mut pipe.queued] {
                        if let Some(buffer) = slot.as_mut()
                            && let Some(submit) = buffer.gpu_pending.take()
                        {
                            pending.push(submit);
                        }
                    }
                }
            }
        }
        for slots in self.screencast_buffers.values_mut() {
            for slot in slots.iter_mut() {
                if let Some(submit) = slot.gpu_pending.take() {
                    pending.push(submit);
                }
            }
        }
        if pending.is_empty() {
            return self.flush_retired_textures();
        }
        let mut device_lost = None;
        for submit in pending {
            if device_lost.is_some() {
                // Device is gone — drop remaining submits without further waits.
                drop(submit);
                continue;
            }
            if let Err(err) = self.finish_gpu_pending(submit) {
                if classify_gpu_error(&err) == PresentFailureClass::DeviceLost {
                    device_lost = Some(err);
                } else {
                    return Err(err);
                }
            }
        }
        if let Some(err) = device_lost {
            return Err(err);
        }
        self.flush_retired_textures()
    }

    fn flush_retired_textures(&mut self) -> anyhow::Result<()> {
        if !self.gpu.surface_textures.has_retired() {
            return Ok(());
        }
        // Epochs leave `in_flight` only via `complete_submit` after a fence wait.
        // Do not prune them from a partial "live" set here — a just-submitted buffer
        // may still be a local before it is parked on an output/screencast slot.
        let Some(compositor) = self.gpu.compositor.take() else {
            if let Some(vulkan) = self.vulkan.as_mut() {
                self.gpu
                    .surface_textures
                    .abandon_all(vulkan.memory_allocator_mut());
            } else {
                self.gpu.surface_textures.forget_retired();
            }
            return Ok(());
        };
        let result = (|| -> anyhow::Result<()> {
            let vulkan = self
                .vulkan
                .as_mut()
                .context("Vulkan missing while flushing retired textures")?;
            let (device, allocator) = vulkan.device_and_allocator_mut();
            self.gpu
                .surface_textures
                .flush_retired(device, &compositor.descriptor_pool, allocator)
        })();
        self.gpu.compositor = Some(compositor);
        result
    }

    fn install_scanout_gpu_pending(
        &mut self,
        buffer: &mut ScanoutBuffer,
        pending: crate::vulkan::PendingGpuSubmit,
        texture_epoch: u64,
    ) -> anyhow::Result<()> {
        // Attach the epoch opened before recording first so a failure finishing the
        // previous submit cannot drop tracking for textures this batch still samples.
        let previous = buffer.gpu_pending.take();
        *buffer.gpu_pending = Some(pending.with_texture_epoch(texture_epoch));
        if let Some(previous) = previous {
            self.finish_gpu_pending(previous)?;
        }
        Ok(())
    }

    fn finish_gpu_pending(
        &mut self,
        pending: crate::vulkan::PendingGpuSubmit,
    ) -> anyhow::Result<()> {
        let epoch = pending.texture_epoch();
        let vulkan = self
            .vulkan
            .as_mut()
            .context("VulkanContext missing while finishing GPU work")?;
        pending.wait(vulkan)?;
        if let Some(epoch) = epoch {
            self.gpu.surface_textures.complete_submit(epoch);
        }
        self.flush_retired_textures()
    }

    fn note_pointer_damage(&mut self, new_x: i32, new_y: i32) {
        if self.any_hw_cursor_capable() {
            for output in self.outputs.values_mut() {
                if output.cursor().is_some_and(|c| c.is_hw_cursor()) {
                    output.dirty.cursor_pos = true;
                }
            }
            return;
        }
        let old = (self.pointer_x, self.pointer_y);
        let damage = match self.cursor_state.draw_ref() {
            CursorDraw::Client(cursor) => cursor_damage_rects(cursor, old, (new_x, new_y)),
            CursorDraw::Default => cursor_damage_rects_default(old, (new_x, new_y)),
            CursorDraw::Hidden => Vec::new(),
        };
        self.pending_damage.extend(damage);
        self.pending_pointer_damage = true;
    }

    fn note_cursor_redraw(&mut self) {
        if self.any_hw_cursor_capable() {
            for output in self.outputs.values_mut() {
                if output.cursor().is_some_and(|c| c.is_hw_cursor()) {
                    output.dirty.cursor_image = true;
                    output.dirty.cursor_pos = true;
                }
            }
            self.cursor_buffer_dirty = true;
            return;
        }
        let pointer = (self.pointer_x, self.pointer_y);
        let rect = match self.cursor_state.draw_ref() {
            CursorDraw::Client(cursor) => cursor_damage_rects(cursor, pointer, pointer),
            CursorDraw::Default => cursor_damage_rects_default(pointer, pointer),
            CursorDraw::Hidden => Vec::new(),
        };
        self.pending_damage.extend(rect);
        self.pending_pointer_damage = true;
    }

    fn any_hw_cursor_capable(&self) -> bool {
        self.outputs
            .values()
            .any(|o| o.cursor().is_some_and(|c| c.is_hw_cursor()))
    }

    pub fn scene_dirty(&self) -> bool {
        self.scene_dirty
    }

    pub fn mark_scene_dirty(&mut self) {
        self.scene_dirty = true;
        self.bump_screencast_content();
    }

    fn mark_dirty_if_active(&mut self) {
        if self.has_presentable_outputs() {
            self.scene_dirty = true;
        }
        // Screencast may capture even when presents are idle (PipeWire DRIVER wake).
        self.bump_screencast_content();
    }

    fn bump_screencast_content(&mut self) {
        self.screencast_content_serial = self.screencast_content_serial.wrapping_add(1).max(1);
    }

    /// Monotonic serial of compositor content relevant to screencast capture.
    pub fn screencast_content_serial(&self) -> u64 {
        self.screencast_content_serial
    }

    /// Content serial last written into screencast slot `(stream_id, index)`, if any.
    pub fn screencast_slot_content_serial(&self, stream_id: u32, index: usize) -> Option<u64> {
        self.screencast_buffers
            .get(&stream_id)?
            .get(index)?
            .content_serial
    }

    /// Forget cached content on all slots for `stream_id` (geometry / size change).
    pub fn invalidate_screencast_content(&mut self, stream_id: u32) {
        if let Some(slots) = self.screencast_buffers.get_mut(&stream_id) {
            for slot in slots {
                slot.content_serial = None;
            }
        }
    }

    fn has_presentable_outputs(&self) -> bool {
        !self.drm_devices.opened().is_empty() || !self.virtual_outputs.is_empty()
    }

    /// Whether any virtual (non-KMS) outputs are registered.
    pub fn has_virtual_outputs(&self) -> bool {
        !self.virtual_outputs.is_empty()
    }

    /// Register or update a virtual output for headless / non-KMS presentation.
    pub fn add_virtual_output(
        &mut self,
        name: String,
        width: u32,
        height: u32,
        refresh_mhz: i32,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            width > 0 && height > 0,
            "virtual output size must be positive"
        );
        let refresh_mhz = refresh_mhz.max(1);
        info!("Virtual output: {name} {width}x{height} @{refresh_mhz} mHz");
        self.virtual_outputs.insert(
            name.clone(),
            VirtualOutput {
                name,
                width,
                height,
                refresh_mhz,
            },
        );
        self.invalidate_present_targets();
        self.mark_dirty_if_active();
        Ok(())
    }

    /// Remove a virtual output and release its scanout resources.
    pub fn remove_virtual_output(&mut self, name: &str, event_loop: &mut EventLoop) {
        if self.virtual_outputs.remove(name).is_some() {
            info!("Removed virtual output {name}");
            self.output_views.remove(name);
            self.invalidate_present_targets();
            if let Some(mut output) = self.outputs.remove(name) {
                self.clear_present_wake(&mut output, event_loop);
                self.release_output_state(output);
            }
        }
    }

    /// Replace the view list used when compositing `output`.
    pub fn set_output_views(&mut self, output: &str, views: Vec<View>) {
        if views.is_empty() {
            self.output_views.remove(output);
        } else {
            self.output_views.insert(output.to_owned(), views);
        }
        self.pending_full_redraw = true;
        self.mark_dirty_if_active();
    }

    /// Add or replace a guide by name.
    pub fn add_guide(&mut self, guide: Guide) {
        if let Some(slot) = self.guides.iter_mut().find(|g| g.name == guide.name) {
            *slot = guide;
        } else {
            self.guides.push(guide);
        }
        self.pending_full_redraw = true;
        self.mark_dirty_if_active();
    }

    /// Remove a guide by name. Returns whether it existed.
    pub fn remove_guide(&mut self, name: &str) -> bool {
        let before = self.guides.len();
        self.guides.retain(|g| g.name != name);
        let removed = self.guides.len() != before;
        if removed {
            self.pending_full_redraw = true;
            self.mark_dirty_if_active();
        }
        removed
    }

    /// Remove all guides.
    pub fn clear_guides(&mut self) {
        if !self.guides.is_empty() {
            self.guides.clear();
            self.pending_full_redraw = true;
            self.mark_dirty_if_active();
        }
    }

    /// Drop views for an output (blank presents until new views are set).
    pub fn clear_output_views(&mut self, output: &str) {
        if self.output_views.remove(output).is_some() {
            self.pending_full_redraw = true;
            self.mark_dirty_if_active();
        }
    }

    /// Snapshot of discovered DRM devices and connectors, with render-device selection marked.
    pub fn drm_device_states(&self) -> Vec<DrmDeviceState> {
        let selected = self.resolved_render_device_path();
        self.drm_devices
            .device_states()
            .into_iter()
            .map(|mut state| {
                state.selected_render_device =
                    selected.as_ref().is_some_and(|path| path == &state.path);
                state
            })
            .collect()
    }

    /// Drain pending udev DRM events; update device paths and/or connectors.
    pub fn dispatch(&mut self) -> anyhow::Result<DrmDispatchResult> {
        let result = self.drm_devices.dispatch()?;
        if result.changed() {
            self.invalidate_present_targets();
        }
        Ok(result)
    }

    /// Opened DRM primary-node paths and fds for event-loop registration.
    pub fn opened_drm_fds(&self) -> Vec<(PathBuf, RawFd)> {
        self.drm_devices
            .opened()
            .iter()
            .map(|(path, device)| (path.clone(), device.fd().as_raw_fd()))
            .collect()
    }

    /// Drain DRM page-flip events, retire buffers, and schedule queued flips.
    pub fn dispatch_page_flips(&mut self, arena: &Arena) -> anyhow::Result<FlipDispatchOutcome> {
        let named = self.dispatch_page_flips_named(arena)?;
        Ok(FlipDispatchOutcome {
            status: named.status,
            completed: named.completed.into_iter().map(|(_, flip)| flip).collect(),
        })
    }

    /// Drain DRM page-flip events and attribute each completion to an output name.
    pub(crate) fn dispatch_page_flips_named<'a>(
        &mut self,
        arena: &'a Arena,
    ) -> anyhow::Result<NamedFlipDispatchOutcome<'a>> {
        let mut fds = allocator_api2::vec::Vec::new_in(arena);
        fds.extend(
            self.drm_devices
                .opened()
                .values()
                .map(|device| device.fd().as_raw_fd()),
        );
        for fd in fds {
            dispatch_drm_events(fd)?;
        }
        let completed = self.flip_events.drain();
        let mut named = allocator_api2::vec::Vec::with_capacity_in(completed.len(), arena);
        for flip in completed {
            let crtc_id = flip.crtc_id;
            if let Some(name) = self.retire_page_flip(crtc_id)? {
                named.push((name, flip));
            }
        }
        Ok(NamedFlipDispatchOutcome {
            status: self.present_status(),
            completed: named,
        })
    }

    /// Replace or insert a surface frame without presenting.
    ///
    /// Order/placement come only from [`Self::sync_surface_scene`] /
    /// [`Self::sync_output_layer_scenes`] (pushed by display).
    pub fn set_surface_frame(&mut self, frame: SurfaceFrame) -> anyhow::Result<()> {
        frame.validate()?;
        let key = (frame.owner_id, frame.surface_id);
        if frame.full_surface {
            self.pending_full_redraw = true;
            self.pending_damage.clear();
            self.pending_surface_buffer_damage.remove(&key);
        } else {
            if let Some(rect) = frame.damage {
                self.pending_damage.push(rect);
            }
            if let Some(commit_rect) = frame.buffer_damage {
                match self.pending_surface_buffer_damage.get_mut(&key) {
                    Some(existing) => {
                        if let Some(merged) = rect_union(*existing, commit_rect) {
                            *existing = merged;
                        }
                    }
                    None => {
                        self.pending_surface_buffer_damage.insert(key, commit_rect);
                    }
                }
            }
        }
        self.dirty_surface_keys.insert(key);
        self.surface_frames.insert(key, frame);
        self.mark_dirty_if_active();
        Ok(())
    }

    pub fn update_surface_frame_position(
        &mut self,
        owner_id: u32,
        surface_id: u32,
        x: i32,
        y: i32,
    ) -> anyhow::Result<()> {
        let key = (owner_id, surface_id);
        let Some(frame) = self.surface_frames.get_mut(&key) else {
            return Ok(());
        };
        if frame.x == x && frame.y == y {
            return Ok(());
        }
        frame.x = x;
        frame.y = y;
        self.pending_full_redraw = true;
        self.pending_damage.clear();
        self.mark_dirty_if_active();
        Ok(())
    }

    /// Replace cached placement and z-order from the display's authoritative
    /// back-to-front desktop scene (excludes layer-shell surfaces).
    ///
    /// Each entry is `(owner, surface, x, y, cover_overlays)`.
    pub fn sync_surface_scene(&mut self, scene: &[(u32, u32, i32, i32, bool)]) {
        let new_order: Vec<(u32, u32)> = scene
            .iter()
            .map(|(owner, surface, _, _, _)| (*owner, *surface))
            .filter(|key| self.surface_frames.contains_key(key))
            .collect();
        let new_cover: HashSet<(u32, u32)> = scene
            .iter()
            .filter(|(_, _, _, _, cover)| *cover)
            .map(|(owner, surface, _, _, _)| (*owner, *surface))
            .filter(|key| self.surface_frames.contains_key(key))
            .collect();
        let mut changed = new_order != self.surface_order || new_cover != self.cover_surface_keys;
        for &(owner, surface, x, y, _) in scene {
            if let Some(frame) = self.surface_frames.get_mut(&(owner, surface))
                && (frame.x != x || frame.y != y)
            {
                frame.x = x;
                frame.y = y;
                changed = true;
            }
        }
        let old_order = std::mem::take(&mut self.surface_order);
        for key in old_order {
            if !new_order.contains(&key) && !self.layer_surface_keys.contains(&key) {
                self.surface_frames.remove(&key);
                self.gpu.surface_textures.remove(key);
                self.dirty_surface_keys.remove(&key);
                self.pending_surface_buffer_damage.remove(&key);
                changed = true;
            }
        }
        self.surface_order = new_order;
        self.cover_surface_keys = new_cover;
        if changed {
            let _ = self.flush_retired_textures();
            self.pending_full_redraw = true;
            self.pending_damage.clear();
            self.mark_dirty_if_active();
        }
    }

    /// Replace per-output layer-shell scenes (output-local coordinates).
    ///
    /// Each entry is `(owner, surface, x, y, band)` with band
    /// `0=background, 1=bottom, 2=top, 3=overlay`.
    ///
    /// Independent of desktop sync order: textures are retained until they leave
    /// both the desktop order and every layer scene.
    pub fn sync_output_layer_scenes(&mut self, scenes: &[(String, Vec<(u32, u32, i32, i32, u8)>)]) {
        let mut new_keys = HashSet::new();
        let mut changed = false;
        let mut new_map = HashMap::new();
        for (output, entries) in scenes {
            let filtered: Vec<_> = entries
                .iter()
                .copied()
                .filter(|(owner, surface, _, _, _)| {
                    self.surface_frames.contains_key(&(*owner, *surface))
                })
                .collect();
            for &(owner, surface, x, y, _) in &filtered {
                new_keys.insert((owner, surface));
                if let Some(frame) = self.surface_frames.get_mut(&(owner, surface))
                    && (frame.x != x || frame.y != y)
                {
                    frame.x = x;
                    frame.y = y;
                    changed = true;
                }
            }
            if self.output_layer_scenes.get(output) != Some(&filtered) {
                changed = true;
            }
            new_map.insert(output.clone(), filtered);
        }
        if self.output_layer_scenes != new_map || self.layer_surface_keys != new_keys {
            changed = true;
        }
        let old_keys = std::mem::take(&mut self.layer_surface_keys);
        for key in old_keys.difference(&new_keys).copied() {
            if !self.surface_order.contains(&key) {
                self.surface_frames.remove(&key);
                self.gpu.surface_textures.remove(key);
                self.dirty_surface_keys.remove(&key);
                self.pending_surface_buffer_damage.remove(&key);
                changed = true;
            }
        }
        self.layer_surface_keys = new_keys;
        self.output_layer_scenes = new_map;
        if changed {
            let _ = self.flush_retired_textures();
            self.pending_full_redraw = true;
            self.pending_damage.clear();
            self.mark_dirty_if_active();
        }
    }

    pub fn remove_surface_frame(&mut self, owner_id: u32, surface_id: u32) -> anyhow::Result<()> {
        let key = (owner_id, surface_id);
        if self.surface_frames.remove(&key).is_some() {
            self.surface_order.retain(|k| *k != key);
            self.cover_surface_keys.remove(&key);
            self.gpu.surface_textures.remove(key);
            self.dirty_surface_keys.remove(&key);
            self.pending_surface_buffer_damage.remove(&key);
            self.flush_retired_textures()?;
            self.pending_full_redraw = true;
            self.pending_damage.clear();
            self.mark_dirty_if_active();
        }
        Ok(())
    }

    /// Drop a cached DMA-BUF import when the corresponding `wl_buffer` is destroyed.
    pub fn remove_dmabuf_buffer(&mut self, owner_id: u32, buffer_id: u32) -> anyhow::Result<()> {
        let (Some(vulkan), Some(compositor)) = (self.vulkan.as_ref(), self.gpu.compositor.as_ref())
        else {
            self.gpu
                .surface_textures
                .forget_dmabuf_buffer(owner_id, buffer_id);
            self.gpu.surface_textures.forget_retired();
            return Ok(());
        };
        self.gpu.surface_textures.remove_dmabuf_buffer(
            vulkan.device(),
            &compositor.descriptor_pool,
            owner_id,
            buffer_id,
        )?;
        self.flush_retired_textures()
    }

    pub fn remove_client_frames(&mut self, owner_id: u32) -> anyhow::Result<()> {
        let before = self.surface_frames.len();
        self.surface_frames
            .retain(|(owner, _), _| *owner != owner_id);
        self.surface_order.retain(|(owner, _)| *owner != owner_id);
        self.cover_surface_keys
            .retain(|(owner, _)| *owner != owner_id);
        self.gpu.surface_textures.remove_client(owner_id);
        let _ = self.flush_retired_textures();
        self.pending_surface_buffer_damage
            .retain(|(owner, _), _| *owner != owner_id);
        let cursor_removed = self
            .cursor_state
            .as_client()
            .is_some_and(|cursor| cursor.owner_id == owner_id);
        if cursor_removed {
            self.cursor_state = CursorState::Default;
        }
        if self.surface_frames.len() != before || cursor_removed {
            self.pending_full_redraw = true;
            self.pending_damage.clear();
            self.mark_dirty_if_active();
        }
        Ok(())
    }

    pub fn cursor_surface_key(&self) -> Option<(u32, u32)> {
        self.cursor_state.surface_key()
    }

    pub fn set_cursor_frame(&mut self, frame: CursorFrame) -> anyhow::Result<()> {
        frame.validate()?;
        self.cursor_state = CursorState::Client(frame);
        self.cursor_buffer_dirty = true;
        self.note_cursor_redraw();
        if self.any_hw_cursor_capable() {
            self.flush_hw_cursors()?;
            if self
                .outputs
                .values()
                .any(|o| o.cursor().is_some_and(|c| c.software && c.plane_id != 0))
            {
                self.pending_pointer_damage = true;
                self.mark_dirty_if_active();
            }
            return Ok(());
        }
        self.mark_dirty_if_active();
        Ok(())
    }

    /// Restore the compositor default cursor (not an explicit client hide).
    pub fn clear_cursor_frame(&mut self) -> anyhow::Result<()> {
        if matches!(self.cursor_state, CursorState::Default) {
            return Ok(());
        }
        self.note_cursor_redraw();
        self.cursor_state = CursorState::Default;
        self.cursor_buffer_dirty = true;
        self.note_cursor_redraw();
        if self.any_hw_cursor_capable() {
            self.flush_hw_cursors()?;
            return Ok(());
        }
        self.mark_dirty_if_active();
        Ok(())
    }

    /// Hide the pointer image entirely (client called set_cursor with null).
    pub fn hide_cursor(&mut self) -> anyhow::Result<()> {
        if matches!(self.cursor_state, CursorState::Hidden) {
            return Ok(());
        }
        self.note_cursor_redraw();
        self.cursor_state = CursorState::Hidden;
        if self.any_hw_cursor_capable() {
            self.flush_hw_cursors()?;
            return Ok(());
        }
        self.mark_dirty_if_active();
        Ok(())
    }

    pub fn update_pointer_position(&mut self, x: i32, y: i32) -> anyhow::Result<()> {
        if self.pointer_x == x && self.pointer_y == y {
            return Ok(());
        }
        self.note_pointer_damage(x, y);
        self.pointer_x = x;
        self.pointer_y = y;
        if self.any_hw_cursor_capable() {
            self.flush_hw_cursors()?;
            return Ok(());
        }
        self.mark_dirty_if_active();
        Ok(())
    }

    pub fn update_cursor_hotspot(&mut self, hotspot_x: i32, hotspot_y: i32) -> anyhow::Result<()> {
        let Some(cursor) = self.cursor_state.as_client() else {
            return Ok(());
        };
        if cursor.hotspot_x == hotspot_x && cursor.hotspot_y == hotspot_y {
            return Ok(());
        }
        let hw = self.any_hw_cursor_capable();
        if !hw {
            let old_hotspot = (cursor.hotspot_x, cursor.hotspot_y);
            let pointer = (self.pointer_x, self.pointer_y);
            let damage_for = |hotspot_x: i32, hotspot_y: i32| {
                let scratch = CursorFrame {
                    owner_id: cursor.owner_id,
                    surface_id: cursor.surface_id,
                    buffer_id: cursor.buffer_id,
                    pixels: Rc::new(Vec::new()),
                    width: cursor.width,
                    height: cursor.height,
                    stride: cursor.stride,
                    format: cursor.format,
                    hotspot_x,
                    hotspot_y,
                    buffer_scale: cursor.buffer_scale,
                    buffer_transform: cursor.buffer_transform,
                    dmabuf: None,
                };
                cursor_damage_rects(&scratch, pointer, pointer)
            };
            self.pending_damage
                .extend(damage_for(old_hotspot.0, old_hotspot.1));
            self.pending_damage.extend(damage_for(hotspot_x, hotspot_y));
            self.pending_pointer_damage = true;
        }
        if let Some(cursor) = self.cursor_state.as_client_mut() {
            cursor.hotspot_x = hotspot_x;
            cursor.hotspot_y = hotspot_y;
        }
        if hw {
            for output in self.outputs.values_mut() {
                if output.cursor().is_some_and(|c| c.is_hw_cursor()) {
                    output.dirty.cursor_pos = true;
                }
            }
            self.flush_hw_cursors()?;
            return Ok(());
        }
        self.mark_dirty_if_active();
        Ok(())
    }

    pub fn flip_idle(&self) -> bool {
        self.present_status().idle
    }
}

impl RenderSink for RendererState {
    fn submit_surface(&mut self, submit: SurfaceSubmit) -> anyhow::Result<()> {
        let dmabuf = submit.dmabuf.map(|exported| DmabufAttachment {
            buffer_id: exported.buffer_id,
            fd: exported.fd,
            drm_fourcc: exported.drm_fourcc,
            offset: exported.offset,
            modifier: exported.modifier,
        });
        // Re-holding a DMA-BUF cancels any deferred protocol release for it.
        if dmabuf.is_some() {
            self.cancel_dmabuf_release_inner(submit.owner_id, submit.buffer_id);
        }
        match submit.role {
            SurfaceSubmitRole::Content => self.set_surface_frame(SurfaceFrame {
                owner_id: submit.owner_id,
                surface_id: submit.surface_id,
                buffer_id: submit.buffer_id,
                pixels: submit.pixels,
                width: submit.width,
                height: submit.height,
                stride: submit.stride,
                format: submit.format,
                x: submit.x,
                y: submit.y,
                buffer_scale: submit.buffer_scale,
                buffer_transform: submit.buffer_transform,
                surface_width: submit.surface_width,
                surface_height: submit.surface_height,
                viewport_src: submit.viewport_src,
                dmabuf,
                damage: submit.damage.map(|rect| DamageRect {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                }),
                buffer_damage: submit.buffer_damage.map(|rect| DamageRect {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                }),
                full_surface: submit.full_surface,
            }),
            SurfaceSubmitRole::Cursor {
                hotspot_x,
                hotspot_y,
            } => self.set_cursor_frame(CursorFrame {
                owner_id: submit.owner_id,
                surface_id: submit.surface_id,
                buffer_id: submit.buffer_id,
                pixels: submit.pixels,
                width: submit.width,
                height: submit.height,
                stride: submit.stride,
                format: submit.format,
                hotspot_x,
                hotspot_y,
                buffer_scale: submit.buffer_scale,
                buffer_transform: submit.buffer_transform,
                dmabuf,
            }),
        }
    }

    fn remove_surface(&mut self, owner_id: u32, surface_id: u32) -> anyhow::Result<()> {
        self.remove_surface_frame(owner_id, surface_id)
    }

    fn remove_buffer(&mut self, owner_id: u32, buffer_id: u32) -> anyhow::Result<()> {
        self.cancel_dmabuf_release_inner(owner_id, buffer_id);
        self.remove_dmabuf_buffer(owner_id, buffer_id)
    }

    fn remove_client(&mut self, owner_id: u32) -> anyhow::Result<()> {
        self.cancel_dmabuf_releases_for_owner(owner_id);
        self.remove_client_frames(owner_id)
    }

    fn schedule_dmabuf_release(&mut self, owner_id: u32, buffer_id: u32) -> DmabufReleaseSchedule {
        self.schedule_dmabuf_release_inner(owner_id, buffer_id)
    }

    fn cancel_dmabuf_release(&mut self, owner_id: u32, buffer_id: u32) {
        self.cancel_dmabuf_release_inner(owner_id, buffer_id);
    }

    fn take_ready_dmabuf_releases(&mut self) -> Vec<(u32, u32)> {
        self.take_ready_dmabuf_releases_inner()
    }

    fn set_desktop_scene(&mut self, scene: &[(u32, u32, i32, i32, bool)]) {
        self.sync_surface_scene(scene);
    }

    fn set_output_layer_scenes(&mut self, scenes: &[(String, Vec<(u32, u32, i32, i32, u8)>)]) {
        self.sync_output_layer_scenes(scenes);
    }

    fn update_surface_position(
        &mut self,
        owner_id: u32,
        surface_id: u32,
        x: i32,
        y: i32,
    ) -> anyhow::Result<()> {
        self.update_surface_frame_position(owner_id, surface_id, x, y)
    }

    fn update_cursor_hotspot(&mut self, hotspot_x: i32, hotspot_y: i32) -> anyhow::Result<()> {
        RendererState::update_cursor_hotspot(self, hotspot_x, hotspot_y)
    }

    fn hide_cursor(&mut self) -> anyhow::Result<()> {
        RendererState::hide_cursor(self)
    }

    fn clear_cursor(&mut self) -> anyhow::Result<()> {
        self.clear_cursor_frame()
    }

    fn update_pointer_position(&mut self, x: i32, y: i32) -> anyhow::Result<()> {
        RendererState::update_pointer_position(self, x, y)
    }

    fn request_present(&mut self) {
        self.mark_dirty_if_active();
    }
}

impl RendererState {
    /// Geometry of the first enabled present target (physical or virtual).
    pub fn primary_output_geometry(&self) -> Option<(String, i32, i32, i32)> {
        let target = self.collect_present_targets().into_iter().next()?;
        Some((
            target.name,
            target.width as i32,
            target.height as i32,
            target.refresh_mhz.max(60_000),
        ))
    }

    /// Push primary present-target geometry through [`DisplayHost`], then sync pointer/views.
    pub fn sync_primary_output_geometry(
        &mut self,
        host: &mut dyn DisplayHost,
    ) -> Option<PrimaryGeometryEffect> {
        let (name, width, height, refresh_mhz) = self.primary_output_geometry()?;
        let width_u = width.max(1) as u32;
        let height_u = height.max(1) as u32;
        let apply = host.apply_primary_output_mode(PrimaryOutputMode {
            name,
            width,
            height,
            refresh_mhz,
        });
        if let Err(err) =
            RenderSink::update_pointer_position(self, apply.pointer_x, apply.pointer_y)
        {
            error!("Unable to sync pointer after output geometry change: {err:#}");
        }
        let outputs_changed = if let Some((name, views)) = apply.updated_views {
            self.set_output_views(&name, views);
            true
        } else {
            false
        };
        Some(PrimaryGeometryEffect {
            width: width_u,
            height: height_u,
            outputs_changed,
        })
    }

    /// Capture a rectangular region of the displayed scanouts as RGBA8 pixels.
    ///
    /// `x`/`y`/`width`/`height` are in global compositor (logical) space. `outputs`
    /// supplies views for mapping that space onto scanout buffers.
    pub fn capture_region(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        outputs: &[Output],
    ) -> anyhow::Result<CapturedImage> {
        anyhow::ensure!(width > 0 && height > 0, "capture region must be positive");
        let dest_w = width as u32;
        let dest_h = height as u32;
        let mut rgba = vec![0u8; (dest_w as usize) * (dest_h as usize) * 4];
        let mut covered = false;

        let regions: Vec<CaptureRegion> = outputs
            .iter()
            .flat_map(|output| CaptureRegion::from_output_views(output, x, y, width, height))
            .collect();

        for region in regions {
            if !self.outputs.contains_key(&region.name) {
                continue;
            }

            if let Some(pending) = self
                .outputs
                .get_mut(&region.name)
                .and_then(|o| o.primary_mut())
                .and_then(|p| p.current.as_mut())
                .and_then(|b| b.gpu_pending.take())
            {
                self.finish_gpu_pending(pending)?;
            }

            let vulkan = self
                .vulkan
                .as_ref()
                .context("Vulkan is not initialized for screenshot capture")?;
            let (format, image_ptr) = {
                let current = self
                    .outputs
                    .get(&region.name)
                    .and_then(|o| o.primary())
                    .and_then(|p| p.current.as_ref())
                    .context("primary buffer missing during capture")?;
                (
                    current.dma_image.format(),
                    &*current.dma_image as *const DmaBufImage,
                )
            };
            let bgra = download_bgra_region(
                vulkan,
                unsafe { &*image_ptr },
                region.fb_x,
                region.fb_y,
                region.fb_w,
                region.fb_h,
            )?;

            blit_bgra_to_rgba(
                &bgra,
                region.fb_w,
                region.fb_h,
                format,
                &mut rgba,
                dest_w,
                dest_h,
                region.dest_x,
                region.dest_y,
                region.logical_w,
                region.logical_h,
            )?;
            covered = true;
        }

        anyhow::ensure!(
            covered,
            "screenshot region does not intersect any presented scanout"
        );

        Ok(CapturedImage {
            width: dest_w,
            height: dest_h,
            rgba,
        })
    }

    /// Allocate exportable buffers for a PipeWire DMA-BUF stream.
    ///
    /// Capture the current pointer image as RGBA8 (for cursor capture sessions).
    pub fn capture_cursor_rgba(&self) -> anyhow::Result<CapturedImage> {
        let Some((_hx, _hy, argb, width, height)) = self.hw_cursor_image_pixels() else {
            // Hidden / incompatible cursor → 1x1 transparent.
            return Ok(CapturedImage {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 0],
            });
        };
        let mut rgba = argb;
        // ARGB little-endian bytes are B,G,R,A → swap to R,G,B,A.
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Ok(CapturedImage {
            width,
            height,
            rgba,
        })
    }

    /// Prefers a single-plane tiled DRM modifier when the GPU supports render+blit
    /// usage; falls back to LINEAR. Returns one [`ScreencastDmaExport`] per buffer
    /// (duplicated fds for the PW thread). Images stay owned by [`RendererState`]
    /// under `stream_id` until [`Self::free_screencast_buffers`].
    pub fn alloc_screencast_buffers(
        &mut self,
        stream_id: u32,
        width: u32,
        height: u32,
        count: usize,
    ) -> anyhow::Result<Vec<ScreencastDmaExport>> {
        anyhow::ensure!(
            width > 0 && height > 0,
            "screencast buffer size must be positive"
        );
        anyhow::ensure!(count > 0, "screencast buffer count must be positive");
        self.free_screencast_buffers(stream_id);

        if let Some(path) = self.resolved_render_device_path() {
            self.ensure_vulkan(Some(&path), None)?;
        } else {
            self.ensure_vulkan(None, None)?;
        }

        let format = vk::Format::B8G8R8A8_UNORM;
        let mut slots = Vec::with_capacity(count);
        let mut exports = Vec::with_capacity(count);
        {
            let vulkan = self
                .vulkan
                .as_mut()
                .context("Vulkan is not initialized for screencast buffers")?;
            vulkan.ensure_scanout_render_pass()?;
            let render_pass = vulkan.scanout_render_pass()?;

            // First allocation picks tiled-or-LINEAR; remaining slots match that modifier.
            let mut chosen_modifier: Option<u64> = None;
            for index in 0..count {
                let image = if let Some(modifier) = chosen_modifier {
                    DmaBufImage::allocate_with_modifiers(
                        vulkan.device(),
                        vulkan.physical_device(),
                        width,
                        height,
                        format,
                        &[modifier],
                    )
                } else {
                    DmaBufImage::allocate_for_screencast(
                        vulkan.device(),
                        vulkan.physical_device(),
                        vulkan.instance(),
                        width,
                        height,
                        format,
                    )
                }
                .with_context(|| format!("allocate screencast buffer {index}"))?;
                if chosen_modifier.is_none() {
                    chosen_modifier = Some(image.modifier());
                }
                let framebuffer = Framebuffer::from_view(
                    vulkan.device(),
                    render_pass,
                    image.view(),
                    image.extent(),
                )
                .with_context(|| format!("create screencast framebuffer {index}"))?;
                let export_fd = image
                    .export_dma_buf()
                    .context("export screencast DMA-BUF")?;
                let pw_fd = dup_owned_fd(export_fd.as_raw_fd())
                    .context("dup screencast DMA-BUF for PipeWire")?;
                let info = ScreencastDmaExport {
                    index,
                    fd: pw_fd,
                    width,
                    height,
                    stride: image.stride(),
                    offset: image.offset(),
                    size: image.size(),
                    modifier: image.modifier(),
                };
                exports.push(info);
                slots.push(ScreencastDmaSlot {
                    image: ManuallyDrop::new(image),
                    framebuffer: ManuallyDrop::new(framebuffer),
                    _export_fd: ManuallyDrop::new(export_fd),
                    in_use: false,
                    fresh: true,
                    gpu_pending: ManuallyDrop::new(None),
                    content_serial: None,
                });
            }
        }
        if let Some(first) = exports.first() {
            info!(
                "Allocated {count} screencast DMA-BUF(s) {}x{} modifier={:#x} stride={}",
                width, height, first.modifier, first.stride
            );
        }
        self.screencast_buffers.insert(stream_id, slots);
        Ok(exports)
    }

    /// Drop capture buffers for `stream_id`, waiting for any in-flight GPU fills.
    pub fn free_screencast_buffers(&mut self, stream_id: u32) {
        if let Err(err) = self.wait_screencast_stream_gpu(stream_id) {
            warn!("Error waiting for screencast GPU work before free: {err:#}");
        }
        self.screencast_buffers.remove(&stream_id);
    }

    /// GPU-blit the compositor region into screencast buffer `index` (does not wait).
    ///
    /// Completion is tracked on the slot; call [`Self::poll_screencast_gpu`] or
    /// [`Self::wait_screencast_buffer_gpu`] before exporting/reading the buffer.
    ///
    /// When `embed_cursor` is true and hardware cursor planes omit the cursor from
    /// scanout, the software cursor is composited into the capture buffer.
    ///
    /// `width`/`height` are the capture rectangle in compositor space.
    /// `dest_width`/`dest_height` are the blit destination size (must fit in the buffer).
    pub fn blit_region_to_screencast_buffer(
        &mut self,
        stream_id: u32,
        index: usize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        dest_width: u32,
        dest_height: u32,
        outputs: &[Output],
        embed_cursor: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(width > 0 && height > 0, "capture region must be positive");
        anyhow::ensure!(
            dest_width > 0 && dest_height > 0,
            "destination size must be positive"
        );
        let regions: Vec<CaptureRegion> = outputs
            .iter()
            .flat_map(|output| CaptureRegion::from_output_views(output, x, y, width, height))
            .collect();
        anyhow::ensure!(
            !regions.is_empty(),
            "screencast region does not intersect any presented scanout"
        );

        let (buf_w, buf_h, fresh) = {
            let slots = self
                .screencast_buffers
                .get(&stream_id)
                .context("screencast buffers missing")?;
            let slot = slots
                .get(index)
                .context("screencast buffer index out of range")?;
            anyhow::ensure!(
                slot.gpu_pending.is_none(),
                "screencast buffer {index} still has pending GPU work"
            );
            let extent = slot.image.extent();
            (extent.width, extent.height, slot.fresh)
        };
        anyhow::ensure!(
            dest_width <= buf_w && dest_height <= buf_h,
            "destination {dest_width}x{dest_height} exceeds buffer {buf_w}x{buf_h}"
        );
        let out_w = dest_width;
        let out_h = dest_height;

        // Wait for source scanout GPU work first.
        let mut source_names = HashSet::new();
        for region in &regions {
            source_names.insert(region.name.clone());
        }
        for name in source_names {
            if let Some(pending) = self
                .outputs
                .get_mut(&name)
                .and_then(|o| o.primary_mut())
                .and_then(|p| p.current.as_mut())
                .and_then(|b| b.gpu_pending.take())
            {
                self.finish_gpu_pending(pending)?;
            }
        }

        let mut batch = GpuWorkBatch::new();
        // Open before any sync/retire so replacements stay blocked until this submit finishes.
        let texture_epoch = self.gpu.surface_textures.begin_submit();
        // Cleared after a successful install; otherwise Drop-path cleanup completes it.
        let mut pending_epoch = Some(texture_epoch);
        let result = (|| -> anyhow::Result<()> {
            // Clear so multi-region / partial coverage never leaves framebuffer garbage.
            {
                let dst_ptr = {
                    let slots = self
                        .screencast_buffers
                        .get(&stream_id)
                        .context("screencast buffers missing")?;
                    let slot = slots
                        .get(index)
                        .context("screencast buffer index out of range")?;
                    &*slot.image as *const DmaBufImage
                };
                let vulkan = self
                    .vulkan
                    .as_mut()
                    .context("Vulkan missing for screencast clear")?;
                unsafe {
                    clear_dma_image_color(
                        vulkan,
                        &mut batch,
                        &*dst_ptr,
                        fresh,
                        [0.0, 0.0, 0.0, 1.0],
                    )?;
                }
            }

            let mut first = false; // dest already defined after clear
            let src_w = width as u32;
            let src_h = height as u32;
            for region in &regions {
                let src_ptr = {
                    let current = self
                        .outputs
                        .get(&region.name)
                        .and_then(|o| o.primary())
                        .and_then(|p| p.current.as_ref())
                        .with_context(|| format!("missing primary buffer {}", region.name))?;
                    &*current.dma_image as *const DmaBufImage
                };
                let dst_ptr = {
                    let slots = self
                        .screencast_buffers
                        .get(&stream_id)
                        .context("screencast buffers missing")?;
                    let slot = slots
                        .get(index)
                        .context("screencast buffer index out of range")?;
                    &*slot.image as *const DmaBufImage
                };
                let dest_x =
                    (u64::from(region.dest_x) * u64::from(out_w) / u64::from(src_w.max(1))) as u32;
                let dest_y =
                    (u64::from(region.dest_y) * u64::from(out_h) / u64::from(src_h.max(1))) as u32;
                let dest_w = (u64::from(region.logical_w) * u64::from(out_w)
                    / u64::from(src_w.max(1)))
                .max(1) as u32;
                let dest_h = (u64::from(region.logical_h) * u64::from(out_h)
                    / u64::from(src_h.max(1)))
                .max(1) as u32;
                let vulkan = self
                    .vulkan
                    .as_mut()
                    .context("Vulkan missing for screencast blit")?;
                // Safety: both images are owned by self and live for this call.
                unsafe {
                    blit_image_region(
                        vulkan,
                        &mut batch,
                        &*src_ptr,
                        &*dst_ptr,
                        region.fb_x,
                        region.fb_y,
                        region.fb_w,
                        region.fb_h,
                        dest_x,
                        dest_y,
                        dest_w,
                        dest_h,
                        first,
                    )?;
                }
                first = false;
            }

            // HW cursor is not in the scanout FB — overlay a software cursor when requested.
            let needs_cursor_overlay = embed_cursor
                && regions.iter().any(|region| {
                    self.outputs
                        .get(&region.name)
                        .is_some_and(|o| o.hw_cursor_active())
                })
                && !matches!(self.cursor_state, CursorState::Hidden);

            if needs_cursor_overlay {
                let pointer_x = self.pointer_x;
                let pointer_y = self.pointer_y;
                let dest_px = ((i64::from(pointer_x) - i64::from(x)) * i64::from(out_w)
                    / i64::from(width.max(1))) as i32;
                let dest_py = ((i64::from(pointer_y) - i64::from(y)) * i64::from(out_h)
                    / i64::from(height.max(1))) as i32;

                let vulkan = self
                    .vulkan
                    .as_mut()
                    .context("Vulkan missing for screencast cursor overlay")?;
                self.gpu.ensure_compositor(vulkan)?;
                vulkan.ensure_scanout_render_pass_load()?;
                let compositor = self
                    .gpu
                    .compositor
                    .take()
                    .context("GPU compositor missing")?;
                let overlay_result = (|| -> anyhow::Result<()> {
                    self.gpu.surface_textures.sync_scene(
                        vulkan,
                        &compositor,
                        &mut batch,
                        &[],
                        self.cursor_state.draw_ref(),
                        &CompositeMode::Full,
                        &HashSet::new(),
                        &HashMap::new(),
                        &[],
                        false,
                    )?;
                    batch.ensure_recording(vulkan)?;
                    let render_pass = vulkan.scanout_render_pass_load()?;
                    let (image_ptr, fb_ptr) = {
                        let slots = self
                            .screencast_buffers
                            .get(&stream_id)
                            .context("screencast buffers missing")?;
                        let slot = slots
                            .get(index)
                            .context("screencast buffer index out of range")?;
                        (
                            &*slot.image as *const DmaBufImage,
                            &*slot.framebuffer as *const Framebuffer,
                        )
                    };
                    // Safety: owned by self for this call.
                    unsafe {
                        overlay_cursor_on_image(
                            vulkan,
                            &mut batch,
                            &compositor,
                            &self.gpu.surface_textures,
                            render_pass,
                            &*image_ptr,
                            &*fb_ptr,
                            out_w,
                            out_h,
                            self.cursor_state.draw_ref(),
                            dest_px,
                            dest_py,
                        )?;
                    }
                    self.gpu
                        .surface_textures
                        .release_acquired_dmabufs(vulkan, &mut batch)?;
                    Ok(())
                })();
                self.gpu.compositor = Some(compositor);
                overlay_result?;
            }

            let vulkan = self
                .vulkan
                .as_mut()
                .context("Vulkan missing for screencast submit")?;
            let pending = std::mem::replace(&mut batch, GpuWorkBatch::new()).submit(vulkan)?;
            let serial = self.screencast_content_serial;
            // install always takes ownership of the epoch (on the slot or via finish).
            let _ = pending_epoch.take();
            self.install_screencast_gpu_pending(stream_id, index, pending, serial, texture_epoch)?;
            Ok(())
        })();
        if let Some(epoch) = pending_epoch.take() {
            self.gpu.surface_textures.discard_acquired_dmabufs();
            if let Some(vulkan) = self.vulkan.as_mut() {
                batch.abandon(vulkan);
            }
            self.gpu.surface_textures.complete_submit(epoch);
        }
        result
    }

    /// Composite only the given surface layers into screencast buffer `index` (does not wait).
    ///
    /// Completion is tracked on the slot; call [`Self::poll_screencast_gpu`] or
    /// [`Self::wait_screencast_buffer_gpu`] before exporting/reading the buffer.
    ///
    /// `origin`/`width`/`height` are the window AABB in compositor space. Layers are
    /// drawn with a view that maps that AABB onto `dest_width`×`dest_height`.
    /// Clear is transparent. When `embed_cursor` is true the pointer is drawn if it
    /// intersects the window.
    pub fn composite_window_to_screencast_buffer(
        &mut self,
        stream_id: u32,
        index: usize,
        layers: &[(u32, u32)],
        origin_x: i32,
        origin_y: i32,
        width: i32,
        height: i32,
        dest_width: u32,
        dest_height: u32,
        embed_cursor: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            width > 0 && height > 0,
            "window capture size must be positive"
        );
        anyhow::ensure!(
            dest_width > 0 && dest_height > 0,
            "destination size must be positive"
        );

        let (buf_w, buf_h, fresh) = {
            let slots = self
                .screencast_buffers
                .get(&stream_id)
                .context("screencast buffers missing")?;
            let slot = slots
                .get(index)
                .context("screencast buffer index out of range")?;
            anyhow::ensure!(
                slot.gpu_pending.is_none(),
                "screencast buffer {index} still has pending GPU work"
            );
            let extent = slot.image.extent();
            (extent.width, extent.height, slot.fresh)
        };
        anyhow::ensure!(
            dest_width <= buf_w && dest_height <= buf_h,
            "destination {dest_width}x{dest_height} exceeds buffer {buf_w}x{buf_h}"
        );

        let frame_layers: Vec<&SurfaceFrame> = layers
            .iter()
            .filter_map(|key| self.surface_frames.get(key))
            .collect();

        let view = View {
            name: String::from("screencast-window"),
            source: (origin_x, origin_y, width, height),
            dest: (0, 0, dest_width as i32, dest_height as i32),
        };

        let draw_cursor = embed_cursor && !matches!(self.cursor_state, CursorState::Hidden);
        let (dest_px, dest_py) = if draw_cursor {
            let (x, y) = lumalla_shared::map_source_to_dest(
                std::slice::from_ref(&view),
                self.pointer_x as f64,
                self.pointer_y as f64,
            );
            (x.round() as i32, y.round() as i32)
        } else {
            (0, 0)
        };

        let mut batch = GpuWorkBatch::new();
        let texture_epoch = self.gpu.surface_textures.begin_submit();
        let composite_result = {
            let vulkan = match self
                .vulkan
                .as_mut()
                .context("Vulkan missing for window screencast")
            {
                Ok(vulkan) => vulkan,
                Err(error) => {
                    self.gpu.surface_textures.complete_submit(texture_epoch);
                    return Err(error);
                }
            };
            if let Err(error) = self.gpu.ensure_compositor(vulkan) {
                // `vulkan` borrow ends when this block returns.
                Err(error)
            } else {
                let Some(compositor) = self.gpu.compositor.take() else {
                    return {
                        self.gpu.surface_textures.complete_submit(texture_epoch);
                        Err(anyhow::anyhow!("GPU compositor missing"))
                    };
                };

                let result = (|| -> anyhow::Result<()> {
                    let cursor = if draw_cursor {
                        self.cursor_state.draw_ref()
                    } else {
                        CursorDraw::Hidden
                    };
                    self.gpu.surface_textures.sync_scene(
                        vulkan,
                        &compositor,
                        &mut batch,
                        &frame_layers,
                        cursor,
                        &CompositeMode::Full,
                        &HashSet::new(),
                        &HashMap::new(),
                        &[],
                        false,
                    )?;

                    vulkan.ensure_scanout_render_pass()?;
                    batch.ensure_recording(vulkan)?;
                    let render_pass = vulkan.scanout_render_pass()?;
                    let image_old_layout = if fresh {
                        vk::ImageLayout::UNDEFINED
                    } else {
                        vk::ImageLayout::GENERAL
                    };

                    let (image_ptr, fb_ptr) = {
                        let slots = self
                            .screencast_buffers
                            .get(&stream_id)
                            .context("screencast buffers missing")?;
                        let slot = slots
                            .get(index)
                            .context("screencast buffer index out of range")?;
                        (
                            &*slot.image as *const DmaBufImage,
                            &*slot.framebuffer as *const Framebuffer,
                        )
                    };

                    let cursor = if draw_cursor {
                        self.cursor_state.draw_ref()
                    } else {
                        CursorDraw::Hidden
                    };
                    // Safety: both are owned by self for this call.
                    unsafe {
                        let linear_filter =
                            dest_width < width as u32 || dest_height < height as u32;
                        composite_layers_to_image(
                            vulkan,
                            &mut batch,
                            &compositor,
                            &self.gpu.surface_textures,
                            render_pass,
                            &*image_ptr,
                            &*fb_ptr,
                            image_old_layout,
                            dest_width,
                            dest_height,
                            [0.0, 0.0, 0.0, 0.0],
                            &view,
                            &frame_layers,
                            cursor,
                            dest_px,
                            dest_py,
                            linear_filter,
                        )?;
                    }
                    self.gpu
                        .surface_textures
                        .release_acquired_dmabufs(vulkan, &mut batch)?;
                    Ok(())
                })();
                self.gpu.compositor = Some(compositor);
                result
            }
        };
        if let Err(error) = composite_result {
            self.gpu.surface_textures.discard_acquired_dmabufs();
            if let Some(vulkan) = self.vulkan.as_mut() {
                batch.abandon(vulkan);
            }
            self.gpu.surface_textures.complete_submit(texture_epoch);
            return Err(error);
        }
        drop(frame_layers);

        let pending = {
            let vulkan = match self
                .vulkan
                .as_mut()
                .context("Vulkan missing for window screencast submit")
            {
                Ok(vulkan) => vulkan,
                Err(error) => {
                    self.gpu.surface_textures.complete_submit(texture_epoch);
                    return Err(error);
                }
            };
            match batch.submit(vulkan) {
                Ok(pending) => pending,
                Err(error) => {
                    self.gpu.surface_textures.complete_submit(texture_epoch);
                    return Err(error);
                }
            }
        };
        let serial = self.screencast_content_serial;
        self.install_screencast_gpu_pending(stream_id, index, pending, serial, texture_epoch)?;
        Ok(())
    }

    fn install_screencast_gpu_pending(
        &mut self,
        stream_id: u32,
        index: usize,
        pending: crate::vulkan::PendingGpuSubmit,
        serial: u64,
        texture_epoch: u64,
    ) -> anyhow::Result<()> {
        let previous = self
            .screencast_buffers
            .get_mut(&stream_id)
            .and_then(|slots| slots.get_mut(index))
            .and_then(|slot| slot.gpu_pending.take());
        if let Some(slot) = self
            .screencast_buffers
            .get_mut(&stream_id)
            .and_then(|slots| slots.get_mut(index))
        {
            // Attach the pre-opened epoch before finishing prior work so tracking
            // cannot be dropped while this batch's textures are still live.
            *slot.gpu_pending = Some(pending.with_texture_epoch(texture_epoch));
            slot.in_use = true;
            slot.fresh = false;
            slot.content_serial = Some(serial);
            if let Some(previous) = previous {
                self.finish_gpu_pending(previous)?;
            }
        } else {
            // Slot vanished; finish immediately so the epoch does not leak.
            if let Some(previous) = previous {
                self.finish_gpu_pending(previous)?;
            }
            self.finish_gpu_pending(pending.with_texture_epoch(texture_epoch))?;
        }
        Ok(())
    }

    /// Capture a window tree into a downscaled RGBA frame via GPU composite + readback.
    pub fn capture_window_for_screencast(
        &mut self,
        stream_id: u32,
        layers: &[(u32, u32)],
        origin_x: i32,
        origin_y: i32,
        width: i32,
        height: i32,
        dest_width: u32,
        dest_height: u32,
        embed_cursor: bool,
    ) -> anyhow::Result<CapturedImage> {
        let index = self
            .next_free_screencast_buffer(stream_id)
            .context("no free screencast buffer for MemFd window capture")?;
        self.composite_window_to_screencast_buffer(
            stream_id,
            index,
            layers,
            origin_x,
            origin_y,
            width,
            height,
            dest_width,
            dest_height,
            embed_cursor,
        )?;
        self.wait_screencast_buffer_gpu(stream_id, index)?;

        let format = {
            let slots = self
                .screencast_buffers
                .get(&stream_id)
                .context("screencast buffers missing after composite")?;
            let slot = slots
                .get(index)
                .context("screencast buffer index out of range")?;
            slot.image.format()
        };

        let vulkan = self
            .vulkan
            .as_ref()
            .context("Vulkan missing for window MemFd readback")?;
        let image_ptr = {
            let slots = self
                .screencast_buffers
                .get(&stream_id)
                .context("screencast buffers missing for readback")?;
            let slot = slots
                .get(index)
                .context("screencast buffer index out of range")?;
            &*slot.image as *const DmaBufImage
        };
        let bgra =
            unsafe { download_bgra_region(vulkan, &*image_ptr, 0, 0, dest_width, dest_height)? };

        self.release_screencast_buffer(stream_id, index);

        let mut rgba = vec![0u8; (dest_width as usize) * (dest_height as usize) * 4];
        let _ = blit_bgra_to_rgba(
            &bgra,
            dest_width,
            dest_height,
            format,
            &mut rgba,
            dest_width,
            dest_height,
            0,
            0,
            dest_width,
            dest_height,
        );
        Ok(CapturedImage {
            width: dest_width,
            height: dest_height,
            rgba,
        })
    }

    /// Capture a region into a downscaled RGBA frame via GPU blit + small readback.
    ///
    /// Uses a free screencast DMA buffer for `stream_id` as staging. `dest_width`/
    /// `dest_height` should be the MemFd size (≤ buffer) so CPU readback stays cheap.
    pub fn capture_region_for_screencast(
        &mut self,
        stream_id: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        dest_width: u32,
        dest_height: u32,
        outputs: &[Output],
        embed_cursor: bool,
    ) -> anyhow::Result<CapturedImage> {
        let index = self
            .next_free_screencast_buffer(stream_id)
            .context("no free screencast buffer for MemFd capture")?;
        self.blit_region_to_screencast_buffer(
            stream_id,
            index,
            x,
            y,
            width,
            height,
            dest_width,
            dest_height,
            outputs,
            embed_cursor,
        )?;
        self.wait_screencast_buffer_gpu(stream_id, index)?;

        let format = {
            let slots = self
                .screencast_buffers
                .get(&stream_id)
                .context("screencast buffers missing after blit")?;
            let slot = slots
                .get(index)
                .context("screencast buffer index out of range")?;
            slot.image.format()
        };

        let vulkan = self
            .vulkan
            .as_ref()
            .context("Vulkan missing for screencast MemFd readback")?;
        let image_ptr = {
            let slots = self
                .screencast_buffers
                .get(&stream_id)
                .context("screencast buffers missing for readback")?;
            let slot = slots
                .get(index)
                .context("screencast buffer index out of range")?;
            &*slot.image as *const DmaBufImage
        };
        // Safety: image is owned by self and lives for this call.
        let bgra =
            unsafe { download_bgra_region(vulkan, &*image_ptr, 0, 0, dest_width, dest_height)? };

        self.release_screencast_buffer(stream_id, index);

        let mut rgba = vec![0u8; (dest_width as usize) * (dest_height as usize) * 4];
        blit_bgra_to_rgba(
            &bgra,
            dest_width,
            dest_height,
            format,
            &mut rgba,
            dest_width,
            dest_height,
            0,
            0,
            dest_width,
            dest_height,
        )?;

        Ok(CapturedImage {
            width: dest_width,
            height: dest_height,
            rgba,
        })
    }

    /// Mark a screencast buffer free for reuse after PipeWire has finished with it.
    pub fn release_screencast_buffer(&mut self, stream_id: u32, index: usize) {
        if let Some(slot) = self
            .screencast_buffers
            .get_mut(&stream_id)
            .and_then(|slots| slots.get_mut(index))
        {
            slot.in_use = false;
        }
    }

    /// Block until GPU fill for one screencast slot completes (MemFd readback path).
    pub fn wait_screencast_buffer_gpu(
        &mut self,
        stream_id: u32,
        index: usize,
    ) -> anyhow::Result<()> {
        let pending = self
            .screencast_buffers
            .get_mut(&stream_id)
            .and_then(|slots| slots.get_mut(index))
            .and_then(|slot| slot.gpu_pending.take());
        let Some(pending) = pending else {
            return Ok(());
        };
        self.finish_gpu_pending(pending)
    }

    /// Block until all in-flight screencast GPU fills for `stream_id` complete.
    pub fn wait_screencast_stream_gpu(&mut self, stream_id: u32) -> anyhow::Result<()> {
        let indices: Vec<usize> = self
            .screencast_buffers
            .get(&stream_id)
            .map(|slots| {
                slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, slot)| slot.gpu_pending.is_some().then_some(i))
                    .collect()
            })
            .unwrap_or_default();
        for index in indices {
            self.wait_screencast_buffer_gpu(stream_id, index)?;
        }
        Ok(())
    }

    /// Whether any screencast slot still has in-flight GPU work.
    pub fn has_pending_screencast_gpu(&self) -> bool {
        self.screencast_buffers
            .values()
            .any(|slots| slots.iter().any(|slot| slot.gpu_pending.is_some()))
    }

    /// Non-blocking: recycle finished screencast GPU fills.
    ///
    /// Returns `(stream_id, buffer_index)` pairs that just became ready to queue
    /// to PipeWire (or read back).
    pub fn poll_screencast_gpu(&mut self) -> anyhow::Result<Vec<(u32, usize)>> {
        let mut pending_keys: Vec<(u32, usize)> = Vec::new();
        for (stream_id, slots) in &self.screencast_buffers {
            for (index, slot) in slots.iter().enumerate() {
                if slot.gpu_pending.is_some() {
                    pending_keys.push((*stream_id, index));
                }
            }
        }

        let mut ready = Vec::new();
        for (stream_id, index) in pending_keys {
            let pending = self
                .screencast_buffers
                .get_mut(&stream_id)
                .and_then(|slots| slots.get_mut(index))
                .and_then(|slot| slot.gpu_pending.take());
            let Some(pending) = pending else {
                continue;
            };
            let epoch = pending.texture_epoch();
            let vulkan = self
                .vulkan
                .as_mut()
                .context("Vulkan missing while polling screencast GPU work")?;
            match pending.try_complete(vulkan)? {
                None => {
                    if let Some(epoch) = epoch {
                        self.gpu.surface_textures.complete_submit(epoch);
                    }
                    let _ = self.flush_retired_textures();
                    ready.push((stream_id, index));
                }
                Some(still) => {
                    if let Some(slot) = self
                        .screencast_buffers
                        .get_mut(&stream_id)
                        .and_then(|slots| slots.get_mut(index))
                    {
                        *slot.gpu_pending = Some(still);
                    } else {
                        // Slot gone while still pending — finish so textures can retire.
                        self.finish_gpu_pending(still)?;
                    }
                }
            }
        }
        Ok(ready)
    }

    /// Next free screencast buffer index, if any.
    pub fn next_free_screencast_buffer(&self, stream_id: u32) -> Option<usize> {
        self.screencast_buffers
            .get(&stream_id)?
            .iter()
            .position(|slot| !slot.in_use && slot.gpu_pending.is_none())
    }

    /// DRM format/modifier pairs clients may use with linux-dmabuf.
    ///
    /// Ensures Vulkan is initialized against the preferred render device so the
    /// advertised set matches what import will accept. Falls back to Vulkan
    /// without a preferred path when no seat-opened DRM device exists yet
    /// (headless / before virtual outputs or DRM activate).
    pub fn supported_dmabuf_formats(&mut self) -> anyhow::Result<Vec<(u32, u64)>> {
        if let Some(path) = self.resolved_render_device_path() {
            self.ensure_vulkan(Some(&path), None)?;
        } else {
            self.ensure_vulkan(None, None)?;
        }
        let vulkan = self
            .vulkan
            .as_ref()
            .context("VulkanContext missing after ensure")?;
        Ok(vulkan.supported_dmabuf_formats())
    }

    /// DRM device path used for linux-dmabuf feedback `main_device` / tranche target.
    ///
    /// Prefers a seat-opened primary node. When none is open (headless / before DRM
    /// activate), falls back to the DRM path of the Vulkan GPU so clients can still
    /// resolve `main_device` via `drmGetDeviceFromDevId`.
    pub fn dmabuf_feedback_device_path(&mut self) -> Option<PathBuf> {
        if let Some(path) = self.resolved_render_device_path() {
            return Some(path);
        }
        if self.vulkan.is_none()
            && let Err(err) = self.ensure_vulkan(None, None)
        {
            warn!("Unable to init Vulkan for dmabuf feedback device: {err:#}");
            return None;
        }
        self.vulkan
            .as_ref()
            .and_then(|v| v.drm_device_path().cloned())
    }

    /// Query GPU dmabuf capabilities and push them to the display host for Wayland advertising.
    pub fn advertise_dmabuf_formats(&mut self, host: &mut dyn DisplayHost) -> anyhow::Result<()> {
        let formats = self.supported_dmabuf_formats()?;
        let device_path = self.dmabuf_feedback_device_path();
        info!(
            "Advertising {} linux-dmabuf format/modifier pairs (main_device={})",
            formats.len(),
            device_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<none>".into())
        );
        host.set_dmabuf_formats(formats, device_path.as_deref());
        Ok(())
    }

    /// Whether `name` is a virtual (non-KMS) present target.
    pub fn output_is_virtual(&self, name: &str) -> bool {
        self.virtual_outputs.contains_key(name)
            || self
                .outputs
                .get(name)
                .is_some_and(|output| output.physical.is_none())
    }

    /// Nominal refresh period for an output present control, in nanoseconds.
    pub fn output_refresh_ns(&self, name: &str) -> Option<u32> {
        self.outputs.get(name).map(|output| {
            output
                .present
                .scheduler
                .frame_period()
                .as_nanos()
                .min(u128::from(u32::MAX)) as u32
        })
    }

    /// Open missing DRM devices via the seat (fresh open after VT resume).
    ///
    /// No-op when the seat backend cannot open devices (headless / no libseat).
    ///
    /// Clears a session-denied halt. Device-lost / recovering guards are left
    /// in place — DRM activate does not heal a lost Vulkan device.
    pub fn activate_drm(&mut self, seat: &SeatState) -> anyhow::Result<()> {
        if !seat.can_open_devices() {
            return Ok(());
        }
        self.drm_devices.activate(seat)?;
        self.refresh_topologies()?;
        self.invalidate_present_targets();
        match &self.present_guard {
            PresentGuard::Halted(PresentHaltReason::SessionDenied { .. }) => {
                self.present_guard = PresentGuard::Running;
                info!("Resuming presents after DRM activate (session denial cleared)");
            }
            PresentGuard::Halted(PresentHaltReason::DeviceLost { detail })
            | PresentGuard::Recovering { detail, .. } => {
                info!(
                    "DRM activate completed but GPU recovery still required: {detail}"
                );
            }
            PresentGuard::Running => {}
        }
        Ok(())
    }

    /// Close seat-opened DRM devices after session disable was acknowledged.
    ///
    /// Pass `event_loop` so armed present-wake timeouts are cancelled before
    /// outputs (and their `wake_ts` boxes) are dropped. Use `None` only on
    /// unwind/Drop paths where the loop is unavailable; armed timespecs are
    /// leaked instead of cancelled.
    pub fn deactivate_drm(&mut self, seat: &SeatState, event_loop: Option<&mut EventLoop>) {
        self.drain_scanouts(event_loop);
        let _ = self.flip_events.drain();
        self.invalidate_present_targets();
        if seat.can_open_devices() {
            self.drm_devices.deactivate(seat);
        }
    }

    /// Whether presents are halted or waiting on GPU recovery.
    pub fn presents_halted(&self) -> bool {
        self.present_guard.blocks_presents()
    }

    /// Current present guard (running / halted / recovering).
    pub fn present_guard(&self) -> &PresentGuard {
        &self.present_guard
    }

    /// Typed halt reason when presents are session-denied or device-lost (not recovering).
    pub fn present_halt_reason(&self) -> Option<&PresentHaltReason> {
        match &self.present_guard {
            PresentGuard::Halted(reason) => Some(reason),
            _ => None,
        }
    }

    /// Consecutive transient present failures since the last successful present.
    pub fn transient_present_failure_count(&self) -> u32 {
        self.transient_present_failures
    }

    /// Short status line for logs / debug IPC (guard class + optional detail).
    pub fn gpu_health_summary(&self) -> String {
        match &self.present_guard {
            PresentGuard::Running => {
                if self.transient_present_failures == 0 {
                    "gpu=running".into()
                } else {
                    format!(
                        "gpu=running transient_failures={}",
                        self.transient_present_failures
                    )
                }
            }
            PresentGuard::Halted(reason) => {
                format!("gpu=halted class={:?} detail={}", reason.class(), reason.detail())
            }
            PresentGuard::Recovering {
                detail,
                attempt,
                next_retry,
            } => {
                let retry_in = next_retry.saturating_duration_since(Instant::now());
                format!(
                    "gpu=recovering attempt={attempt} retry_in={retry_in:?} detail={detail}"
                )
            }
        }
    }

    /// Handle a present/GPU error: skip frame, halt for session denial, or start device recovery.
    pub(crate) fn handle_present_failure(
        &mut self,
        err: &anyhow::Error,
        event_loop: Option<&mut EventLoop>,
    ) {
        match classify_gpu_error(err) {
            PresentFailureClass::Transient => self.note_transient_present_failure(err),
            PresentFailureClass::SessionDenied => self.halt_presents_session_denied(err),
            PresentFailureClass::DeviceLost => {
                self.begin_device_lost_recovery(err, event_loop);
            }
        }
    }

    fn note_transient_present_failure(&mut self, err: &anyhow::Error) {
        self.transient_present_failures = self.transient_present_failures.saturating_add(1);
        let count = self.transient_present_failures;
        // Log the first failure, then every 60th, to avoid per-frame spam.
        if count == 1 || count.is_multiple_of(60) {
            warn!("Transient present failure ({count} consecutive): {err:#}");
        }
    }

    fn note_present_success(&mut self) {
        if self.transient_present_failures > 0 {
            info!(
                "Present recovered after {} transient failure(s)",
                self.transient_present_failures
            );
            self.transient_present_failures = 0;
        }
    }

    fn halt_presents_session_denied(&mut self, err: &anyhow::Error) {
        if self.present_guard.blocks_presents() {
            return;
        }
        let reason = PresentHaltReason::SessionDenied {
            detail: format!("{err:#}"),
        };
        error!(
            "Halting presents after {:?}: {}",
            reason.class(),
            reason.detail()
        );
        self.present_guard = PresentGuard::Halted(reason);
    }

    /// Tear down the lost Vulkan device and attempt recreate (with backoff on failure).
    fn begin_device_lost_recovery(
        &mut self,
        err: &anyhow::Error,
        mut event_loop: Option<&mut EventLoop>,
    ) {
        if self.present_guard.is_recovering() {
            return;
        }
        let detail = format!("{err:#}");
        error!("GPU device lost; tearing down Vulkan for recreate: {detail}");
        self.teardown_vulkan_after_device_lost(event_loop.as_deref_mut());
        self.finish_or_schedule_device_lost_recreate(detail, 0, event_loop);
    }

    /// Drop GPU-owned resources after `VK_ERROR_DEVICE_LOST` without closing DRM.
    fn teardown_vulkan_after_device_lost(&mut self, mut event_loop: Option<&mut EventLoop>) {
        let names: Vec<String> = self.outputs.keys().cloned().collect();
        for name in names {
            let Some(output) = self.outputs.get_mut(&name) else {
                continue;
            };
            match event_loop.as_deref_mut() {
                Some(event_loop) => {
                    if let Err(wake_err) = output.present.clear_wake(event_loop) {
                        warn!(
                            "Unable to clear present wake during device-lost teardown: {wake_err}"
                        );
                        output.present.abandon_wake();
                    }
                }
                None => output.present.abandon_wake(),
            }
        }
        let _ = self.flip_events.drain();

        for output in self.outputs.values_mut() {
            // Force a full modeset on the next successful present (old FBs are gone).
            output.physical = None;
            if let Some(planes) = output.planes.take() {
                for buffer in planes.drain_buffers() {
                    // Device is lost — do not wait; Drop tears Vulkan objects down.
                    drop(buffer);
                }
            }
        }

        self.screencast_buffers.clear();
        self.scanout_pool.clear();
        self.pending_dmabuf_releases.clear();
        self.gpu.clear(self.vulkan.as_mut());
        self.vulkan = None;
        self.invalidate_present_targets();
        self.pending_full_redraw = true;
        self.pending_damage.clear();
        self.pending_surface_buffer_damage.clear();
        self.pending_pointer_damage = true;
        self.cursor_buffer_dirty = true;
        self.dirty_surface_keys.clear();
        for output in self.outputs.values_mut() {
            output.present.content_dirty = true;
            output.dirty.mark_all();
        }
        self.scene_dirty = !self.outputs.is_empty();
    }

    fn finish_or_schedule_device_lost_recreate(
        &mut self,
        detail: String,
        attempt: u32,
        event_loop: Option<&mut EventLoop>,
    ) {
        match self.recreate_vulkan_after_device_lost() {
            Ok(()) => {
                info!(
                    "Vulkan recreated after device lost (attempt {})",
                    attempt.max(1)
                );
                self.present_guard = PresentGuard::Running;
                self.transient_present_failures = 0;
                self.pending_full_redraw = true;
                self.cursor_buffer_dirty = true;
                self.pending_pointer_damage = true;
                for output in self.outputs.values_mut() {
                    output.present.content_dirty = true;
                    output.dirty.mark_all();
                    output.damage_history.clear();
                }
                self.scene_dirty = !self.outputs.is_empty();
            }
            Err(recreate_err) => {
                let next_attempt = attempt.saturating_add(1).max(1);
                let delay = device_lost_backoff(next_attempt);
                let next_retry = Instant::now() + delay;
                warn!(
                    "Vulkan recreate failed after device lost (attempt {next_attempt}, retry in {delay:?}): {recreate_err:#}"
                );
                self.present_guard = PresentGuard::Recovering {
                    detail,
                    attempt: next_attempt,
                    next_retry,
                };
                if let Some(event_loop) = event_loop {
                    if let Err(wake_err) = self.arm_device_lost_recovery_wake(event_loop, next_retry)
                    {
                        warn!("Unable to arm device-lost recovery wake: {wake_err}");
                    }
                }
            }
        }
    }

    /// Arm one output wake so recreate is retried when backoff elapses.
    pub(crate) fn arm_device_lost_recovery_wake(
        &mut self,
        event_loop: &mut EventLoop,
        next_retry: Instant,
    ) -> std::io::Result<()> {
        let Some(name) = self.outputs.keys().next().cloned() else {
            return Ok(());
        };
        let now = Instant::now();
        let remaining = next_retry.saturating_duration_since(now).max(Duration::from_millis(1));
        let (sec, nsec) = lumalla_shared::monotonic_deadline_after(remaining)?;
        if let Some(control) = self.outputs.get_mut(&name).map(|o| &mut o.present) {
            control.set_wake(event_loop, sec, nsec)?;
            debug!(
                "Armed device-lost recovery wake on {name} in {remaining:?}"
            );
        }
        Ok(())
    }

    fn recreate_vulkan_after_device_lost(&mut self) -> anyhow::Result<()> {
        // Prefer the configured/seat DRM path; fall back to virtual-only init.
        if let Some(path) = self.resolved_render_device_path() {
            self.ensure_vulkan_forced(Some(&path))?;
        } else if !self.virtual_outputs.is_empty() {
            self.ensure_vulkan_forced(None)?;
        } else {
            // No outputs yet — still try a pathless context so recovery can complete.
            self.ensure_vulkan_forced(None)?;
        }
        let vulkan = self
            .vulkan
            .as_mut()
            .context("Vulkan missing after device-lost recreate")?;
        self.gpu.ensure_compositor(vulkan)?;
        Ok(())
    }

    /// If device-lost recovery is due, attempt Vulkan recreate.
    pub fn try_recover_gpu_if_needed(&mut self, mut event_loop: Option<&mut EventLoop>) {
        if !self.present_guard.recovery_due(Instant::now()) {
            return;
        }
        let (detail, attempt, need_teardown) = match &self.present_guard {
            PresentGuard::Recovering {
                detail, attempt, ..
            } => (detail.clone(), *attempt, false),
            PresentGuard::Halted(PresentHaltReason::DeviceLost { detail }) => {
                (detail.clone(), 0, true)
            }
            _ => return,
        };
        if need_teardown {
            self.teardown_vulkan_after_device_lost(event_loop.as_deref_mut());
        }
        info!(
            "Retrying Vulkan recreate after device lost (attempt {})",
            attempt.saturating_add(1)
        );
        self.finish_or_schedule_device_lost_recreate(detail, attempt, event_loop);
    }

    /// Close removed / open newly discovered DRM devices while the seat is active.
    pub fn reconcile_drm(
        &mut self,
        seat: &SeatState,
        event_loop: &mut EventLoop,
    ) -> anyhow::Result<()> {
        if !seat.can_open_devices() {
            return Ok(());
        }
        self.drain_scanouts(Some(event_loop));
        let _ = self.flip_events.drain();
        self.invalidate_present_targets();
        self.drm_devices.reconcile(seat)?;
        self.refresh_topologies()
    }

    fn refresh_topologies(&mut self) -> anyhow::Result<()> {
        self.topologies.clear();
        for (path, device) in self.drm_devices.opened() {
            match probe_device_topology(device.fd().as_raw_fd(), path.clone()) {
                Ok(topo) => {
                    info!(
                        "DRM topology on {}: {} CRTCs, {} planes ({} overlays free)",
                        path.display(),
                        topo.crtcs.len(),
                        topo.planes.len(),
                        topo.free_overlays.len()
                    );
                    self.topologies.insert(path.clone(), topo);
                }
                Err(err) => warn!(
                    "Failed to probe DRM topology on {}: {err:#}",
                    path.display()
                ),
            }
        }
        Ok(())
    }

    fn drain_scanouts(&mut self, mut event_loop: Option<&mut EventLoop>) {
        let outputs: Vec<OutputState> = self.outputs.drain().map(|(_, s)| s).collect();
        for mut output in outputs {
            match event_loop.as_deref_mut() {
                Some(event_loop) => self.clear_present_wake(&mut output, event_loop),
                None => {
                    output.present.abandon_wake();
                    self.free_present_wake_tokens
                        .push(output.present.wake_token);
                }
            }
            self.disable_and_release_output_state(output);
        }
        self.scanout_pool.clear();
        self.topologies.clear();
        self.invalidate_surface_textures();
    }

    /// Cancel (or abandon) a present wake and recycle its timeout token.
    fn clear_present_wake(&mut self, output: &mut OutputState, event_loop: &mut EventLoop) {
        if let Err(err) = output.present.clear_wake(event_loop) {
            warn!(
                "Unable to clear present wake token {}: {err}",
                output.present.wake_token
            );
            output.present.abandon_wake();
        }
        self.free_present_wake_tokens
            .push(output.present.wake_token);
    }

    /// Free plane buffers without touching KMS state (e.g. remode of the same CRTC).
    fn release_output_state(&mut self, output: OutputState) {
        if let Some(planes) = output.planes {
            for buffer in planes.drain_buffers() {
                self.release_scanout_buffer(buffer);
            }
        }
    }

    /// Blank/power-down a physical output, then free its plane buffers.
    ///
    /// Caller must clear/abandon the present wake first.
    fn disable_and_release_output_state(&mut self, output: OutputState) {
        if let Some(physical) = output.physical.as_ref() {
            self.disable_hw_cursor_plane(&output);
            self.disable_physical_output(physical);
        }
        self.release_output_state(output);
    }

    fn disable_hw_cursor_plane(&self, output: &OutputState) {
        let Some(physical) = output.physical.as_ref() else {
            return;
        };
        let Some(cursor) = output.cursor() else {
            return;
        };
        if cursor.plane_id == 0 {
            return;
        }
        let Some(props) = cursor.props.as_ref() else {
            return;
        };
        let Some(device) = self.drm_devices.opened().get(&physical.drm_path) else {
            return;
        };
        if let Err(err) = atomic_set_cursor_plane(
            device.fd(),
            cursor.plane_id,
            props,
            0,
            0,
            0,
            0,
            0,
            0,
            false,
            true,
        ) {
            warn!(
                "Failed to disable cursor plane {} on {}: {err:#}",
                cursor.plane_id, physical.output.connector_name
            );
        }
    }

    fn disable_physical_output(&self, physical: &PhysicalOutput) {
        let Some(device) = self.drm_devices.opened().get(&physical.drm_path) else {
            warn!(
                "Cannot disable {}: DRM device {} is not open",
                physical.output.connector_name,
                physical.drm_path.display()
            );
            return;
        };
        match atomic_disable_output(device.fd(), &physical.output) {
            Ok(()) => info!(
                "Disabled output {} (CRTC {})",
                physical.output.connector_name, physical.output.crtc_id
            ),
            Err(err) => warn!(
                "Failed to disable output {}: {err:#}",
                physical.output.connector_name
            ),
        }
    }

    /// Wait for any in-flight flip, then disable CRTC and drop the output planes.
    fn disable_and_release_named_scanout(&mut self, name: &str, event_loop: &mut EventLoop) {
        if self
            .outputs
            .get(name)
            .is_some_and(|output| output.primary_flip_busy())
        {
            if let Err(err) = self.wait_for_connector_flip(name) {
                warn!("Waiting for flip before disabling {name}: {err:#}");
            }
        }
        if let Some(mut output) = self.outputs.remove(name) {
            self.clear_present_wake(&mut output, event_loop);
            self.disable_and_release_output_state(output);
        }
    }

    /// Immediately modeset-off connectors that config marks disabled.
    ///
    /// Covers both scanouts we already own and connected connectors that were
    /// never presented (e.g. left active by firmware / a previous compositor).
    fn apply_output_config_disables(&mut self, event_loop: &mut EventLoop) {
        let scanout_disable: Vec<String> = self
            .outputs
            .keys()
            .filter(|name| {
                self.output_configs
                    .get(*name)
                    .is_some_and(|config| !config.enabled)
            })
            .cloned()
            .collect();
        for name in scanout_disable {
            self.disable_and_release_named_scanout(&name, event_loop);
        }

        let mut unresolved: Vec<(PathBuf, ConnectedOutput)> = Vec::new();
        for (path, device) in self.drm_devices.opened() {
            let mut used_crtcs = HashSet::new();
            for scanout in self.outputs.values() {
                if let Some(physical) = scanout.physical.as_ref() {
                    if &physical.drm_path == path {
                        used_crtcs.insert(physical.output.crtc_id);
                    }
                }
            }

            for connector in device.connectors() {
                let disabled = self
                    .output_configs
                    .get(&connector.name)
                    .is_some_and(|config| !config.enabled);
                if !disabled || !connector.connected || self.outputs.contains_key(&connector.name) {
                    continue;
                }
                match resolve_connected_output(
                    device.fd().as_raw_fd(),
                    connector.connector_id,
                    None,
                    &mut used_crtcs,
                ) {
                    Ok(Some(output)) => unresolved.push((path.clone(), output)),
                    Ok(None) => {}
                    Err(err) => warn!("Cannot resolve {} for disable: {err:#}", connector.name),
                }
            }
        }

        for (path, output) in unresolved {
            let Some(device) = self.drm_devices.opened().get(&path) else {
                continue;
            };
            match atomic_disable_output(device.fd(), &output) {
                Ok(()) => info!(
                    "Disabled output {} (CRTC {})",
                    output.connector_name, output.crtc_id
                ),
                Err(err) => warn!(
                    "Failed to disable output {}: {err:#}",
                    output.connector_name
                ),
            }
        }
    }

    fn release_scanout_buffer(&mut self, mut buffer: ScanoutBuffer) {
        if let Err(err) = self.wait_scanout_gpu(&mut buffer) {
            warn!("Failed waiting for GPU work before releasing scanout buffer: {err:#}");
        }
        self.scanout_pool.release(buffer);
    }

    /// Select the Vulkan render device (`None` = auto).
    pub fn set_render_device(&mut self, path: Option<PathBuf>) -> anyhow::Result<()> {
        info!("Render device config: {path:?}");
        self.render_device = path;
        self.invalidate_present_targets();
        self.mark_dirty_if_active();
        Ok(())
    }

    /// Merge per-connector output config.
    pub fn set_output_configs(
        &mut self,
        configs: Vec<OutputConfig>,
        event_loop: &mut EventLoop,
    ) -> anyhow::Result<()> {
        for config in configs {
            info!(
                "Output config: {} enabled={} mode={:?}",
                config.name, config.enabled, config.mode_name
            );
            self.output_configs.insert(config.name.clone(), config);
        }
        self.invalidate_present_targets();
        self.apply_output_config_disables(event_loop);
        self.mark_dirty_if_active();
        Ok(())
    }

    /// Run a present pass when `force` is set or the scene is dirty.
    ///
    /// Presents every presentable output (legacy bulk path). Prefer
    /// [`Self::present_named`] / [`Self::arm_presents`] for per-output pacing.
    pub fn present(
        &mut self,
        color: [f32; 4],
        force: bool,
        event_loop: &mut EventLoop,
    ) -> anyhow::Result<PresentOutcome> {
        self.try_recover_gpu_if_needed(Some(event_loop));
        if self.presents_halted() {
            return Ok(PresentOutcome {
                presented: false,
                status: self.present_status(),
                timings: None,
            });
        }
        if !force && !self.scene_dirty {
            return Ok(PresentOutcome {
                presented: false,
                status: self.present_status(),
                timings: None,
            });
        }
        let started = Instant::now();
        let (status, presented_count) = self.present_enabled_outputs(color, event_loop)?;
        let presented = presented_count > 0 && !self.presents_halted();
        if presented {
            self.scene_dirty = false;
            for output in self.outputs.values_mut() {
                output.present.content_dirty = false;
            }
            self.note_present_success();
        }
        // Soft failures leave scene_dirty set so the next pass retries.
        Ok(PresentOutcome {
            presented,
            status,
            timings: presented.then_some(FrameTimings {
                render_duration: started.elapsed(),
            }),
        })
    }

    /// Present a single named output when `force` is set or that output is content-dirty.
    pub fn present_named(
        &mut self,
        name: &str,
        color: [f32; 4],
        force: bool,
        event_loop: &mut EventLoop,
    ) -> anyhow::Result<PresentOutcome> {
        self.try_recover_gpu_if_needed(Some(event_loop));
        if self.presents_halted() {
            return Ok(PresentOutcome {
                presented: false,
                status: self.present_status(),
                timings: None,
            });
        }
        let content_dirty = self
            .outputs
            .get(name)
            .is_some_and(|o| o.present.content_dirty);
        if !force && !content_dirty && !self.scene_dirty {
            return Ok(PresentOutcome {
                presented: false,
                status: self.present_status(),
                timings: None,
            });
        }
        let started = Instant::now();
        let presented = self.present_one_named(name, color, event_loop)?;
        Ok(PresentOutcome {
            presented,
            status: self.present_status(),
            timings: presented.then_some(FrameTimings {
                render_duration: started.elapsed(),
            }),
        })
    }

    /// Returns whether GPU/DRM work was submitted for `name`.
    fn present_one_named(
        &mut self,
        name: &str,
        color: [f32; 4],
        event_loop: &mut EventLoop,
    ) -> anyhow::Result<bool> {
        if self.presents_halted() {
            return Ok(false);
        }
        match self.ensure_vulkan_ready(Some(event_loop)) {
            Ok(false) => return Ok(false),
            Ok(true) => {}
            Err(err) => {
                error!("Unable to initialize Vulkan for present: {err:#}");
                self.handle_present_failure(&err, Some(event_loop));
                return Ok(false);
            }
        }
        if let Err(err) = self.flush_hw_cursors() {
            if is_unrecoverable_present_error(&err) {
                error!("Hardware cursor flush failed: {err:#}");
                self.handle_present_failure(&err, Some(event_loop));
                return Ok(false);
            }
            warn!("Hardware cursor flush failed: {err:#}");
        }

        self.ensure_present_targets_cached();
        let Some(target) = self
            .cached_present_targets
            .as_ref()
            .and_then(|targets| targets.iter().find(|t| t.name == name).cloned())
        else {
            warn!("No present target named {name}");
            return Ok(false);
        };

        // Preserve global damage until every content-dirty output has presented.
        let other_dirty = self
            .outputs
            .iter()
            .any(|(n, o)| n != name && o.present.content_dirty);
        let damage_snapshot = if other_dirty {
            Some((
                self.pending_damage.clone(),
                self.pending_surface_buffer_damage.clone(),
                self.pending_full_redraw,
                self.pending_pointer_damage,
                self.cursor_buffer_dirty,
                self.dirty_surface_keys.clone(),
            ))
        } else {
            None
        };
        if other_dirty {
            // Each selectively presented output needs a full redraw of its scanout.
            self.pending_full_redraw = true;
        }

        let mut presented = false;
        match self.present_one_output(&target, color) {
            Ok(()) => {
                presented = true;
                self.note_present_success();
                if let Some(scanout) = self.outputs.get(&target.name) {
                    if let Some(physical) = scanout.physical.as_ref() {
                        debug!(
                            "Presented {} on {} (CRTC {}, {}x{}@{}Hz)",
                            physical.output.connector_name,
                            physical.drm_path.display(),
                            physical.output.crtc_id,
                            physical.output.mode.width(),
                            physical.output.mode.height(),
                            physical.output.mode.refresh_hz()
                        );
                    } else {
                        debug!(
                            "Presented virtual output {} ({}x{})",
                            target.name, target.width, target.height
                        );
                    }
                }
            }
            Err(err) => {
                // Unrecoverable paths log once inside handle_present_failure /
                // begin_device_lost_recovery; transient failures are rate-limited there.
                if !matches!(classify_gpu_error(&err), PresentFailureClass::Transient) {
                    if let Some(physical) = target.physical.as_ref() {
                        error!(
                            "Failed to present {} on {}: {err:#}",
                            target.name,
                            physical.drm_path.display()
                        );
                    } else {
                        error!("Failed to present virtual output {}: {err:#}", target.name);
                    }
                }
                self.handle_present_failure(&err, Some(event_loop));
            }
        }

        if let Some((
            pending_damage,
            pending_surface_buffer_damage,
            pending_full_redraw,
            pending_pointer_damage,
            cursor_buffer_dirty,
            dirty_surface_keys,
        )) = damage_snapshot
        {
            self.pending_damage = pending_damage;
            self.pending_surface_buffer_damage = pending_surface_buffer_damage;
            self.pending_full_redraw = pending_full_redraw || self.pending_full_redraw;
            self.pending_pointer_damage = pending_pointer_damage || self.pending_pointer_damage;
            self.cursor_buffer_dirty = cursor_buffer_dirty || self.cursor_buffer_dirty;
            self.dirty_surface_keys.extend(dirty_surface_keys);
        }

        // Drop scanouts for outputs that are no longer presentable (cached names).
        let keep: HashSet<String> = self
            .cached_present_targets
            .as_ref()
            .map(|targets| targets.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default();
        let stale: Vec<String> = self
            .outputs
            .keys()
            .filter(|n| !keep.contains(*n))
            .cloned()
            .collect();
        for stale_name in stale {
            self.disable_and_release_named_scanout(&stale_name, event_loop);
        }

        Ok(presented)
    }

    /// Present a solid clear on every enabled connected or virtual output.
    ///
    /// Physical targets allocate buffers on the selected render GPU and import them
    /// on each output's DRM card. Virtual targets composite without KMS export.
    /// Failures are logged per output.
    ///
    /// Unchanged physical modes schedule a non-blocking page-flip; the previous FB
    /// stays alive until [`Self::dispatch_page_flips`] reports completion.
    /// Virtual presents complete after GPU work with no flip wait.
    pub fn present_enabled_outputs(
        &mut self,
        color: [f32; 4],
        event_loop: &mut EventLoop,
    ) -> anyhow::Result<(PresentStatus, usize)> {
        self.try_recover_gpu_if_needed(Some(event_loop));
        if self.presents_halted() {
            return Ok((self.present_status(), 0));
        }
        match self.ensure_vulkan_ready(Some(event_loop)) {
            Ok(false) => return Ok((self.present_status(), 0)),
            Ok(true) => {}
            Err(err) => {
                error!("Unable to initialize Vulkan for present: {err:#}");
                self.handle_present_failure(&err, Some(event_loop));
                return Ok((self.present_status(), 0));
            }
        }
        if let Err(err) = self.flush_hw_cursors() {
            if is_unrecoverable_present_error(&err) {
                error!("Hardware cursor flush failed: {err:#}");
                self.handle_present_failure(&err, Some(event_loop));
                return Ok((self.present_status(), 0));
            }
            warn!("Hardware cursor flush failed: {err:#}");
        }

        self.ensure_present_targets_cached();
        let targets = self.collect_present_targets();
        if targets.is_empty() {
            warn!("No enabled connected or virtual outputs to present");
            let stale: Vec<String> = self.outputs.keys().cloned().collect();
            for name in stale {
                self.disable_and_release_named_scanout(&name, event_loop);
            }
            return Ok((self.present_status(), 0));
        }

        let keep: HashSet<String> = targets.iter().map(|t| t.name.clone()).collect();
        let mut presented = 0usize;
        for target in targets {
            match self.present_one_output(&target, color) {
                Ok(()) => {
                    if let Some(scanout) = self.outputs.get(&target.name) {
                        if let Some(physical) = scanout.physical.as_ref() {
                            debug!(
                                "Presented {} on {} (CRTC {}, {}x{}@{}Hz)",
                                physical.output.connector_name,
                                physical.drm_path.display(),
                                physical.output.crtc_id,
                                physical.output.mode.width(),
                                physical.output.mode.height(),
                                physical.output.mode.refresh_hz()
                            );
                        } else {
                            debug!(
                                "Presented virtual output {} ({}x{})",
                                target.name, target.width, target.height
                            );
                        }
                    }
                    presented += 1;
                }
                Err(err) => {
                    if !matches!(classify_gpu_error(&err), PresentFailureClass::Transient) {
                        if let Some(physical) = target.physical.as_ref() {
                            error!(
                                "Failed to present {} on {}: {err:#}",
                                target.name,
                                physical.drm_path.display()
                            );
                        } else {
                            error!(
                                "Failed to present virtual output {}: {err:#}",
                                target.name
                            );
                        }
                    }
                    self.handle_present_failure(&err, Some(event_loop));
                    if self.presents_halted() {
                        break;
                    }
                }
            }
        }

        let stale: Vec<String> = self
            .outputs
            .keys()
            .filter(|name| !keep.contains(*name))
            .cloned()
            .collect();
        for name in stale {
            self.disable_and_release_named_scanout(&name, event_loop);
        }
        debug!("Presented {presented} output(s)");
        if presented > 0 {
            self.note_present_success();
        }
        Ok((self.present_status(), presented))
    }

    fn invalidate_present_targets(&mut self) {
        self.cached_present_targets = None;
    }

    fn ensure_present_targets_cached(&mut self) {
        if self.cached_present_targets.is_some() {
            return;
        }
        self.cached_present_targets = Some(self.resolve_present_targets());
    }

    /// Returns cached present targets when available, otherwise resolves once.
    fn collect_present_targets(&self) -> Vec<PresentTarget> {
        if let Some(cached) = &self.cached_present_targets {
            return cached.clone();
        }
        self.resolve_present_targets()
    }

    fn resolve_present_targets(&self) -> Vec<PresentTarget> {
        let mut targets = Vec::new();

        for (drm_path, device) in self.drm_devices.opened() {
            let mut used_crtcs = HashSet::new();
            for connector in device.connectors() {
                if !connector.connected {
                    continue;
                }

                let config = self.output_configs.get(&connector.name);
                let enabled = config.map(|c| c.enabled).unwrap_or(true);
                if !enabled {
                    info!("Skipping disabled output {}", connector.name);
                    continue;
                }

                let mode_name = config.and_then(|c| c.mode_name.as_deref());
                match resolve_connected_output(
                    device.fd().as_raw_fd(),
                    connector.connector_id,
                    mode_name,
                    &mut used_crtcs,
                ) {
                    Ok(Some(output)) => {
                        let refresh_mhz = (output.mode.refresh_hz() as i32)
                            .saturating_mul(1000)
                            .max(1);
                        targets.push(PresentTarget {
                            name: connector.name.clone(),
                            width: output.mode.width(),
                            height: output.mode.height(),
                            refresh_mhz,
                            physical: Some(PhysicalPresent {
                                drm_path: drm_path.clone(),
                                output,
                            }),
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error!(
                            "Failed to resolve output {} on {}: {err:#}",
                            connector.name,
                            drm_path.display()
                        );
                    }
                }
            }
        }

        for virtual_output in self.virtual_outputs.values() {
            // Prefer the DRM connector when names collide.
            if targets.iter().any(|t| t.name == virtual_output.name) {
                continue;
            }
            targets.push(PresentTarget {
                name: virtual_output.name.clone(),
                width: virtual_output.width,
                height: virtual_output.height,
                refresh_mhz: virtual_output.refresh_mhz,
                physical: None,
            });
        }

        targets.sort_by(|a, b| a.name.cmp(&b.name));
        targets
    }

    fn present_status(&self) -> PresentStatus {
        PresentStatus {
            idle: !self.has_pending_flips(),
        }
    }

    fn has_pending_flips(&self) -> bool {
        self.outputs
            .values()
            .any(|output| output.primary_flip_busy())
    }

    fn present_one_output(
        &mut self,
        target: &PresentTarget,
        color: [f32; 4],
    ) -> anyhow::Result<()> {
        let mut buffer = self.render_scanout_buffer(target, color)?;

        let Some(physical) = target.physical.as_ref() else {
            return self.complete_virtual_present(&target.name, buffer);
        };

        let reuse_mode = self.outputs.get(&target.name).is_some_and(|prev| {
            prev.physical
                .as_ref()
                .is_some_and(|p| p.matches_target(&physical.drm_path, &physical.output))
        });

        if reuse_mode {
            return self.schedule_or_queue_flip(&target.name, buffer);
        }

        if self
            .outputs
            .get(&target.name)
            .is_some_and(|output| output.primary_flip_busy())
        {
            self.wait_for_connector_flip(&target.name)?;
        }

        self.wait_scanout_gpu(&mut buffer)?;

        let drm_device = self
            .drm_devices
            .opened()
            .get(&physical.drm_path)
            .with_context(|| {
                format!(
                    "DRM device {} is no longer open",
                    physical.drm_path.display()
                )
            })?;

        let mode_blob = ModeBlob::create(drm_device.fd(), &physical.output.mode)
            .context("Failed to create MODE_ID property blob")?;

        let fb_id = buffer
            .drm_fb_id()
            .context("KMS present requires a DRM framebuffer")?;
        atomic_modeset(drm_device.fd(), &physical.output, mode_blob.id(), fb_id)
            .context("Failed atomic modeset")?;

        let zpos = self
            .topologies
            .get(&physical.drm_path)
            .and_then(|topo| topo.plane(physical.output.plane_id))
            .map(|p| p.zpos)
            .unwrap_or(0);

        let cursor_plane: Option<DrmPlaneInfo> = self
            .topologies
            .get(&physical.drm_path)
            .and_then(|topo| topo.cursor_for_crtc(physical.output.crtc_index))
            .cloned();

        let physical_output = PhysicalOutput {
            drm_path: physical.drm_path.clone(),
            output: physical.output.clone(),
            mode_blob,
        };

        let old_buffers = {
            let disable = self.outputs.get(&target.name).and_then(|output| {
                let physical = output.physical.as_ref()?;
                let cursor = output.cursor()?;
                if cursor.plane_id == 0 {
                    return None;
                }
                let props = cursor.props.clone()?;
                Some((
                    physical.drm_path.clone(),
                    cursor.plane_id,
                    props,
                    physical.output.connector_name.clone(),
                ))
            });
            if let Some((drm_path, plane_id, props, name)) = disable {
                if let Some(device) = self.drm_devices.opened().get(&drm_path) {
                    if let Err(err) = atomic_set_cursor_plane(
                        device.fd(),
                        plane_id,
                        &props,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        false,
                        true,
                    ) {
                        warn!("Failed to disable cursor plane {plane_id} on {name}: {err:#}");
                    }
                }
            }
            self.outputs
                .get_mut(&target.name)
                .and_then(|output| output.planes.take())
                .map(|planes| planes.drain_buffers())
                .unwrap_or_default()
        };
        for old in old_buffers {
            self.release_scanout_buffer(old);
        }

        if let Some(output) = self.outputs.get_mut(&target.name) {
            output.id = OutputId::physical(
                physical.drm_path.clone(),
                physical.output.connector_id,
                target.name.clone(),
            );
            output.physical = Some(physical_output);
            let planes = output.ensure_planes(
                physical.output.plane_id,
                zpos,
                target.width,
                target.height,
                cursor_plane.as_ref(),
            );
            planes.primary.current = Some(buffer);
            planes.primary.pending = None;
            planes.primary.queued = None;
            output.dirty.cursor_image = true;
            output.dirty.cursor_pos = true;
        } else {
            let token = match self.alloc_present_wake_token() {
                Ok(token) => token,
                Err(_) => PRESENT_WAKE_TOKEN_BASE,
            };
            let mut output = OutputState::new(
                OutputId::physical(
                    physical.drm_path.clone(),
                    physical.output.connector_id,
                    target.name.clone(),
                ),
                OutputPresentControl::new(token, target.refresh_mhz),
                self.alloc_output_content_owner(),
            );
            output.physical = Some(physical_output);
            let planes = output.ensure_planes(
                physical.output.plane_id,
                zpos,
                target.width,
                target.height,
                cursor_plane.as_ref(),
            );
            planes.primary.current = Some(buffer);
            output.dirty.cursor_image = true;
            output.dirty.cursor_pos = true;
            self.outputs.insert(target.name.clone(), output);
        }
        let _ = self.flush_hw_cursors();
        Ok(())
    }

    /// Finish a virtual present immediately after GPU work (no KMS flip).
    fn complete_virtual_present(
        &mut self,
        name: &str,
        mut buffer: ScanoutBuffer,
    ) -> anyhow::Result<()> {
        self.wait_scanout_gpu(&mut buffer)?;

        let width = buffer.key.width;
        let height = buffer.key.height;

        let old_buffers = if let Some(output) = self.outputs.get_mut(name) {
            output.physical = None;
            output.id = OutputId::virtual_output(name.to_string());
            let planes = output.ensure_primary_planes(0, 0, width, height);
            planes.primary.software = false;
            let old_current = planes.primary.current.replace(buffer);
            let old_pending = planes.primary.pending.take();
            let old_queued = planes.primary.queued.take();
            [old_current, old_pending, old_queued]
        } else {
            let token = match self.alloc_present_wake_token() {
                Ok(token) => token,
                Err(_) => PRESENT_WAKE_TOKEN_BASE,
            };
            let mut output = OutputState::new(
                OutputId::virtual_output(name.to_string()),
                OutputPresentControl::new(token, 60_000),
                self.alloc_output_content_owner(),
            );
            let planes = output.ensure_primary_planes(0, 0, width, height);
            planes.primary.current = Some(buffer);
            self.outputs.insert(name.to_string(), output);
            [None, None, None]
        };

        for old in old_buffers.into_iter().flatten() {
            self.release_scanout_buffer(old);
        }
        Ok(())
    }

    fn render_scanout_buffer(
        &mut self,
        target: &PresentTarget,
        color: [f32; 4],
    ) -> anyhow::Result<ScanoutBuffer> {
        let width = target.width;
        let height = target.height;
        let format = vk::Format::B8G8R8A8_UNORM;
        let fourcc = vulkan_to_drm_fourcc(format)
            .with_context(|| format!("Vulkan format {format:?} has no DRM fourcc mapping"))?;

        let mut buffer = {
            let vulkan = self
                .vulkan
                .as_mut()
                .context("VulkanContext missing during present")?;
            if let Some(physical) = target.physical.as_ref() {
                let drm_device = self
                    .drm_devices
                    .opened()
                    .get(&physical.drm_path)
                    .with_context(|| {
                        format!(
                            "DRM device {} is no longer open",
                            physical.drm_path.display()
                        )
                    })?;
                self.scanout_pool.acquire(
                    vulkan,
                    &physical.drm_path,
                    drm_device.fd(),
                    width,
                    height,
                    format,
                    fourcc,
                )?
            } else {
                self.scanout_pool
                    .acquire_virtual(vulkan, width, height, format, fourcc)?
            }
        };
        self.wait_scanout_gpu(&mut buffer)?;

        let _pending_damage = std::mem::take(&mut self.pending_damage);
        let pending_surface_buffer_damage = std::mem::take(&mut self.pending_surface_buffer_damage);
        let force_full = self.pending_full_redraw;
        let hw_cursor = self
            .outputs
            .get(&target.name)
            .is_some_and(|o| o.hw_cursor_active());
        let pointer_damage = self.pending_pointer_damage && !hw_cursor;
        let cursor_buffer_dirty = self.cursor_buffer_dirty && !hw_cursor;
        let dirty_surfaces = std::mem::take(&mut self.dirty_surface_keys);
        self.pending_full_redraw = false;
        if !hw_cursor {
            self.pending_pointer_damage = false;
            self.cursor_buffer_dirty = false;
        } else {
            // Keep flags only if some software-cursor output still needs them.
            if !self
                .outputs
                .values()
                .any(|o| o.cursor().is_some_and(|c| c.software))
            {
                self.pending_pointer_damage = false;
                self.cursor_buffer_dirty = false;
            }
        }

        let views = self
            .output_views
            .get(&target.name)
            .cloned()
            .unwrap_or_default();
        // Non-identity / offset views need full redraws (global damage ≠ output-local,
        // and cursor damage is already output-native). Identity views at the global
        // origin can use partial damage directly.
        let (views_force_full, output_local_damage) =
            match identity_fullscreen_view_origin(&views, width, height) {
                Some((0, 0)) => (false, _pending_damage),
                Some((origin_x, origin_y)) if !(pointer_damage || cursor_buffer_dirty) => (
                    false,
                    translate_damage_list(&_pending_damage, -origin_x, -origin_y),
                ),
                _ => (true, Vec::new()),
            };
        let mut composite_mode = prepare_gpu_composite(
            width,
            height,
            &output_local_damage,
            force_full || views_force_full,
            buffer.fresh,
        );

        let mut batch = GpuWorkBatch::new();

        // Buffer-age path: when the recycled back buffer still holds a recent frame,
        // expand damage across missed presents and LOAD those pixels in place.
        // Never seed-copy from the live front buffer — layout changes / reads of the
        // KMS FB cause one-frame flicker on some laptop panels (esp. while scrolling).
        let (next_serial, content_owner) = self
            .outputs
            .get(&target.name)
            .map(|o| (o.present_serial.wrapping_add(1), o.content_owner))
            .unwrap_or((1, NO_CONTENT_OWNER));
        let mut age_repaired = false;
        // History must record this frame's damage only (not the age-expanded rect).
        let frame_damage = match &composite_mode {
            CompositeMode::Partial(regions) => regions.first().copied(),
            CompositeMode::Full => None,
        };
        if let (Some(current), CompositeMode::Partial(_)) = (frame_damage, &composite_mode) {
            let age = scanout_buffer_age(
                buffer.fresh,
                buffer.content_owner,
                buffer.content_serial,
                content_owner,
                next_serial,
            );
            if let Some(age) = age {
                let history = self
                    .outputs
                    .get(&target.name)
                    .map(|o| o.damage_history.entries())
                    .unwrap_or_default();
                if let Some(expanded) = expand_damage_for_buffer_age(current, &history, age) {
                    if upload_rect_covers_most(expanded, width, height) {
                        composite_mode = CompositeMode::Full;
                    } else {
                        composite_mode = CompositeMode::Partial(vec![expanded]);
                        age_repaired = true;
                    }
                }
            }
        }

        if matches!(composite_mode, CompositeMode::Partial(_)) && !age_repaired {
            // Age history cannot repair this back buffer safely — full redraw.
            composite_mode = CompositeMode::Full;
        }

        let history_damage = match &composite_mode {
            CompositeMode::Full => None,
            CompositeMode::Partial(_) => frame_damage,
        };

        let layers: Vec<&SurfaceFrame> = self
            .surface_order
            .iter()
            .filter(|key| !self.cover_surface_keys.contains(*key))
            .filter_map(|key| self.surface_frames.get(key))
            .collect();
        let cover_layers: Vec<&SurfaceFrame> = self
            .surface_order
            .iter()
            .filter(|key| self.cover_surface_keys.contains(*key))
            .filter_map(|key| self.surface_frames.get(key))
            .collect();
        let empty_layer_scene = Vec::new();
        let layer_scene = self
            .output_layer_scenes
            .get(&target.name)
            .unwrap_or(&empty_layer_scene);
        let below_layers: Vec<&SurfaceFrame> = layer_scene
            .iter()
            .filter(|(_, _, _, _, band)| *band <= 1)
            .filter_map(|(owner, surface, _, _, _)| self.surface_frames.get(&(*owner, *surface)))
            .collect();
        let above_layers: Vec<&SurfaceFrame> = layer_scene
            .iter()
            .filter(|(_, _, _, _, band)| *band >= 2)
            .filter_map(|(owner, surface, _, _, _)| self.surface_frames.get(&(*owner, *surface)))
            .collect();
        let mut sync_layers = layers.clone();
        sync_layers.extend(cover_layers.iter().copied());
        sync_layers.extend(below_layers.iter().copied());
        sync_layers.extend(above_layers.iter().copied());
        let cursor = if hw_cursor {
            CursorDraw::Hidden
        } else {
            self.cursor_state.draw_ref()
        };
        let pointer_x = self.pointer_x;
        let pointer_y = self.pointer_y;

        {
            let vulkan = self
                .vulkan
                .as_mut()
                .context("VulkanContext missing during present")?;

            self.gpu.ensure_compositor(vulkan)?;
            let compositor = self
                .gpu
                .compositor
                .take()
                .context("GPU compositor missing after init")?;
            // Drop CPU rasters no longer referenced by current guides.
            {
                let live: std::collections::HashSet<_> = self
                    .guides
                    .iter()
                    .filter(|guide| !guide.label.is_empty())
                    .map(|guide| {
                        crate::bitmap_font::GuideLabelKey::new(
                            guide.label.clone(),
                            guide.effective_label_color(),
                        )
                    })
                    .collect();
                self.gpu.guide_labels.retain(|key| live.contains(key));
            }
            // Open before sync_scene so textures retired while recording stay blocked
            // by this submit's epoch until the fence completes.
            let texture_epoch = self.gpu.surface_textures.begin_submit();
            let mut pending_epoch = Some(texture_epoch);
            let gpu_result = (|| -> anyhow::Result<()> {
                self.gpu.surface_textures.sync_scene(
                    vulkan,
                    &compositor,
                    &mut batch,
                    &sync_layers,
                    cursor,
                    &composite_mode,
                    &dirty_surfaces,
                    &pending_surface_buffer_damage,
                    &output_local_damage,
                    cursor_buffer_dirty,
                )?;

                self.gpu.surface_textures.prune_guide_labels(
                    vulkan.device(),
                    &compositor.descriptor_pool,
                    self.guides.len() as u32,
                )?;

                {
                    let GpuRenderResources {
                        guide_labels,
                        surface_textures,
                        ..
                    } = &mut self.gpu;
                    for (index, guide) in self.guides.iter().enumerate() {
                        if guide.label.is_empty() {
                            continue;
                        }
                        let color = guide.effective_label_color();
                        let key =
                            crate::bitmap_font::GuideLabelKey::new(guide.label.clone(), color);
                        let raster = guide_labels.get_or_rasterize(&guide.label, color);
                        surface_textures.sync_guide_label(
                            vulkan,
                            &compositor,
                            &mut batch,
                            index as u32,
                            &key,
                            &raster.pixels,
                            raster.width,
                            raster.height,
                        )?;
                    }
                }

                vulkan.ensure_scanout_render_pass()?;
                batch.ensure_recording(vulkan)?;
                let render_pass = match &composite_mode {
                    CompositeMode::Full => vulkan.scanout_render_pass()?,
                    CompositeMode::Partial(_) => {
                        vulkan.ensure_scanout_render_pass_load()?;
                        vulkan.scanout_render_pass_load()?
                    }
                };
                let scanout_old_layout = if buffer.fresh {
                    vk::ImageLayout::UNDEFINED
                } else {
                    vk::ImageLayout::GENERAL
                };
                composite_to_scanout(
                    vulkan,
                    &mut batch,
                    &compositor,
                    &self.gpu.surface_textures,
                    render_pass,
                    &buffer.dma_image,
                    &buffer.framebuffer,
                    scanout_old_layout,
                    width,
                    height,
                    color,
                    composite_mode,
                    &views,
                    &layers,
                    &below_layers,
                    &above_layers,
                    &cover_layers,
                    &self.guides,
                    cursor,
                    pointer_x,
                    pointer_y,
                )
                .context("Failed to GPU-composite scene to scanout buffer")?;
                self.gpu
                    .surface_textures
                    .release_acquired_dmabufs(vulkan, &mut batch)?;
                Ok(())
            })();
            if let Err(error) = gpu_result {
                batch.abandon(vulkan);
                self.gpu.surface_textures.discard_acquired_dmabufs();
                if let Some(epoch) = pending_epoch.take() {
                    self.gpu.surface_textures.complete_submit(epoch);
                }
                self.gpu.compositor = Some(compositor);
                // Finish other outputs' in-flight work, then wipe texture state.
                if let Err(wait_err) = self.wait_all_pending_gpu() {
                    if classify_gpu_error(&wait_err) == PresentFailureClass::DeviceLost {
                        // Prefer the wait error so recovery classifies as device lost.
                        self.gpu.surface_textures.clear();
                        let _ = self.flush_retired_textures();
                        return Err(wait_err);
                    }
                    warn!("Failed waiting for GPU work after composite error: {wait_err:#}");
                }
                self.gpu.surface_textures.clear();
                let _ = self.flush_retired_textures();
                return Err(error);
            }
            self.gpu.compositor = Some(compositor);

            let pending = match std::mem::replace(&mut batch, GpuWorkBatch::new()).submit(vulkan) {
                Ok(pending) => pending,
                Err(error) => {
                    if let Some(epoch) = pending_epoch.take() {
                        self.gpu.surface_textures.complete_submit(epoch);
                    }
                    return Err(error);
                }
            };
            // install takes ownership of the epoch on the scanout buffer.
            let _ = pending_epoch.take();
            self.install_scanout_gpu_pending(&mut buffer, pending, texture_epoch)?;
            // sync_scene may have retired replaced textures; free any unblocked ones.
            let _ = self.flush_retired_textures();
            buffer.fresh = false;
            buffer.content_serial = next_serial;
            buffer.content_owner = content_owner;
        }
        if let Some(output) = self.outputs.get_mut(&target.name) {
            output.present_serial = next_serial;
            output.damage_history.push(history_damage);
        }

        Ok(buffer)
    }

    fn schedule_or_queue_flip(
        &mut self,
        connector_name: &str,
        mut buffer: ScanoutBuffer,
    ) -> anyhow::Result<()> {
        let (drm_path, output, flip_busy) = {
            let state = self
                .outputs
                .get(connector_name)
                .context("Missing output for page-flip")?;
            let physical = state
                .physical
                .as_ref()
                .context("Page-flip requires a physical output")?;
            (
                physical.drm_path.clone(),
                physical.output.clone(),
                state.primary_flip_busy(),
            )
        };

        if flip_busy {
            // Keep GPU work in flight while the previous flip waits for vblank —
            // only the eventual KMS submit (below / on retire) needs the fence.
            let primary = self
                .outputs
                .get_mut(connector_name)
                .and_then(|o| o.primary_mut())
                .context("Missing primary plane while queueing flip")?;
            if let Some(old) = primary.queued.replace(buffer) {
                self.release_scanout_buffer(old);
            }
            return Ok(());
        }

        // Buffer is about to become the scanout FB — rendering must be finished.
        self.wait_scanout_gpu(&mut buffer)?;

        let fb_id = buffer
            .drm_fb_id()
            .context("Page-flip requires a DRM framebuffer")?;
        let flip_result = {
            let device =
                self.drm_devices.opened().get(&drm_path).with_context(|| {
                    format!("DRM device {} is no longer open", drm_path.display())
                })?;
            atomic_page_flip(device.fd(), &output, fb_id, self.flip_events.as_ref())
        };

        match flip_result {
            Ok(()) => {
                let primary = self
                    .outputs
                    .get_mut(connector_name)
                    .and_then(|o| o.primary_mut())
                    .context("Missing primary plane after scheduling flip")?;
                primary.pending = Some(buffer);
                Ok(())
            }
            Err(err) => {
                if is_drm_permission_denied(&err) {
                    self.release_scanout_buffer(buffer);
                    return Err(err).context(
                        "DRM page-flip permission denied; not retrying with blocking commit",
                    );
                }
                warn!("Async page-flip failed on {connector_name}: {err:#}; using blocking update");
                {
                    let device = self.drm_devices.opened().get(&drm_path).with_context(|| {
                        format!("DRM device {} is no longer open", drm_path.display())
                    })?;
                    if let Err(blocking_err) = atomic_set_plane_fb(device.fd(), &output, fb_id) {
                        self.release_scanout_buffer(buffer);
                        if is_drm_permission_denied(&blocking_err) {
                            return Err(blocking_err)
                                .context("DRM blocking plane update permission denied");
                        }
                        return Err(blocking_err)
                            .context("Failed blocking plane FB update after page-flip error");
                    }
                }
                let (old, dropped_pending, dropped_queued) = {
                    let primary = self
                        .outputs
                        .get_mut(connector_name)
                        .and_then(|o| o.primary_mut())
                        .context("Missing primary plane after blocking flip fallback")?;
                    let old = primary.current.replace(buffer);
                    let dropped_pending = primary.pending.take();
                    let dropped_queued = primary.queued.take();
                    (old, dropped_pending, dropped_queued)
                };
                for old in [old, dropped_pending, dropped_queued].into_iter().flatten() {
                    self.release_scanout_buffer(old);
                }
                Ok(())
            }
        }
    }

    fn wait_scanout_gpu(&mut self, buffer: &mut ScanoutBuffer) -> anyhow::Result<()> {
        let Some(pending) = buffer.gpu_pending.take() else {
            return Ok(());
        };
        self.finish_gpu_pending(pending)
    }

    fn retire_page_flip(&mut self, crtc_id: u32) -> anyhow::Result<Option<String>> {
        let Some(connector_name) = self.outputs.iter().find_map(|(name, output)| {
            output
                .physical
                .as_ref()
                .is_some_and(|p| p.output.crtc_id == crtc_id)
                .then(|| name.clone())
        }) else {
            warn!("Ignoring page-flip completion for unknown CRTC {crtc_id}");
            return Ok(None);
        };

        let (old, queued) = {
            let primary = self
                .outputs
                .get_mut(&connector_name)
                .and_then(|o| o.primary_mut())
                .context("Missing primary plane during flip retirement")?;
            let Some(new_current) = primary.pending.take() else {
                warn!("Page-flip completion without pending buffer on {connector_name}");
                return Ok(Some(connector_name));
            };
            let old = primary.current.replace(new_current);
            let queued = primary.queued.take();
            (old, queued)
        };
        if let Some(old) = old {
            self.release_scanout_buffer(old);
        }

        if let Some(queued) = queued {
            self.schedule_or_queue_flip(&connector_name, queued)?;
        }
        Ok(Some(connector_name))
    }

    /// Update HW cursor planes for all outputs (pos/image). Software fallbacks stay on primary.
    pub(crate) fn flush_hw_cursors(&mut self) -> anyhow::Result<()> {
        if !self.any_hw_cursor_capable() {
            return Ok(());
        }
        if self.vulkan.is_none() && !matches!(self.cursor_state, CursorState::Hidden) {
            // Defer until Vulkan is ready; dirty flags remain set.
            return Ok(());
        }

        let pointer_x = self.pointer_x;
        let pointer_y = self.pointer_y;
        let hidden = matches!(self.cursor_state, CursorState::Hidden);
        let names: Vec<String> = self.outputs.keys().cloned().collect();
        let active_name = self.output_name_for_pointer(pointer_x, pointer_y);

        for name in names {
            let needs = self.outputs.get(&name).is_some_and(|o| {
                o.cursor().is_some_and(|c| c.is_hw_cursor())
                    && (o.dirty.cursor_pos || o.dirty.cursor_image || hidden)
            });
            if !needs {
                continue;
            }

            let show_here = active_name.as_ref() == Some(&name) && !hidden;
            if let Err(err) =
                self.commit_hw_cursor_on_output(&name, show_here, pointer_x, pointer_y)
            {
                if is_drm_busy(&err) {
                    // Pending primary flip / prior cursor update — retry next motion/present.
                    continue;
                }
                warn!("HW cursor update failed on {name}: {err:#}; falling back to software");
                if let Some(output) = self.outputs.get(&name) {
                    self.disable_hw_cursor_plane(output);
                }
                if let Some(output) = self.outputs.get_mut(&name) {
                    if let Some(cursor) = output.cursor_mut() {
                        cursor.software = true;
                    }
                    output.dirty.cursor_pos = false;
                    output.dirty.cursor_image = false;
                }
                self.pending_pointer_damage = true;
                self.cursor_buffer_dirty = true;
                self.mark_dirty_if_active();
            } else if let Some(output) = self.outputs.get_mut(&name) {
                output.dirty.cursor_pos = false;
                output.dirty.cursor_image = false;
            }
        }
        Ok(())
    }

    fn output_name_for_pointer(&self, pointer_x: i32, pointer_y: i32) -> Option<String> {
        let mut fallback = None;
        for (name, output) in &self.outputs {
            if output.physical.is_none() {
                continue;
            }
            let views = self.output_views.get(name).cloned().unwrap_or_default();
            if views.is_empty() {
                // No views yet: treat as covering global origin-sized mode if pointer in range.
                if let Some(primary) = output.primary() {
                    let w = primary.geometry.crtc_w as i32;
                    let h = primary.geometry.crtc_h as i32;
                    if pointer_x >= 0 && pointer_y >= 0 && pointer_x < w && pointer_y < h {
                        return Some(name.clone());
                    }
                }
                fallback = fallback.or(Some(name.clone()));
                continue;
            }
            if view_at_source(&views, pointer_x as f64, pointer_y as f64).is_some() {
                return Some(name.clone());
            }
            fallback = fallback.or(Some(name.clone()));
        }
        fallback
    }

    fn commit_hw_cursor_on_output(
        &mut self,
        name: &str,
        show: bool,
        pointer_x: i32,
        pointer_y: i32,
    ) -> anyhow::Result<()> {
        let (drm_path, crtc_id, plane_id, props, need_image, mode_w, mode_h) = {
            let output = self.outputs.get(name).context("missing output")?;
            let physical = output
                .physical
                .as_ref()
                .context("HW cursor requires physical output")?;
            let cursor = output.cursor().context("missing cursor pipeline")?;
            if cursor.software || cursor.plane_id == 0 {
                anyhow::bail!("cursor plane not in HW mode");
            }
            let props = cursor
                .props
                .clone()
                .context("cursor plane missing atomic props")?;
            if let Some(info) = self
                .topologies
                .get(&physical.drm_path)
                .and_then(|t| t.plane(cursor.plane_id))
            {
                if !info.formats.is_empty() && !info.formats.contains(&DRM_FORMAT_ARGB8888) {
                    anyhow::bail!("cursor plane does not advertise AR24");
                }
            }
            (
                physical.drm_path.clone(),
                physical.output.crtc_id,
                cursor.plane_id,
                props,
                output.dirty.cursor_image || cursor.current.is_none(),
                physical.output.mode.width(),
                physical.output.mode.height(),
            )
        };

        if !show {
            let device = self
                .drm_devices
                .opened()
                .get(&drm_path)
                .with_context(|| format!("DRM device {} is not open", drm_path.display()))?;
            // Blocking: caller may release the current cursor FB after detach.
            atomic_set_cursor_plane(device.fd(), plane_id, &props, 0, 0, 0, 0, 0, 0, false, true)?;
            if let Some(cursor) = self.outputs.get_mut(name).and_then(|o| o.cursor_mut()) {
                cursor.geometry = PlaneGeometry::cursor(0, 0, 0, 0);
            }
            return Ok(());
        }

        let (hotspot_x, hotspot_y, pixels, width, height) = self
            .hw_cursor_image_pixels()
            .context("cursor image not HW-compatible")?;

        let views = self.output_views.get(name).cloned().unwrap_or_default();
        let (local_x, local_y) =
            pointer_to_output_local(&views, pointer_x, pointer_y, mode_w, mode_h);
        let crtc_x = local_x - hotspot_x;
        let crtc_y = local_y - hotspot_y;

        // Upload into a side buffer first — do not install/release until KMS has
        // switched the plane to the new FB (RmFB of the live cursor FB glitches).
        let new_image = if need_image {
            Some(self.create_hw_cursor_fb(&drm_path, &pixels, width, height)?)
        } else {
            None
        };

        let fb_id = new_image
            .as_ref()
            .and_then(|b| b.drm_fb_id())
            .or_else(|| {
                self.outputs
                    .get(name)
                    .and_then(|o| o.cursor())
                    .and_then(|c| c.current.as_ref())
                    .and_then(|b| b.drm_fb_id())
            })
            .context("cursor plane has no FB")?;

        // Probe once when uploading a new image.
        if need_image {
            let device = self
                .drm_devices
                .opened()
                .get(&drm_path)
                .with_context(|| format!("DRM device {} is not open", drm_path.display()))?;
            atomic_set_cursor_plane(
                device.fd(),
                plane_id,
                &props,
                crtc_id,
                fb_id,
                crtc_x,
                crtc_y,
                width,
                height,
                true,
                false,
            )
            .context("cursor plane TEST_ONLY rejected")?;
        }

        // Block only when replacing the FB so RmFB is safe. Position-only moves stay
        // NONBLOCK so drag/motion does not freeze the compositor on every vblank.
        let block_for_fb_release = new_image.is_some();
        let device = self
            .drm_devices
            .opened()
            .get(&drm_path)
            .with_context(|| format!("DRM device {} is not open", drm_path.display()))?;
        atomic_set_cursor_plane(
            device.fd(),
            plane_id,
            &props,
            crtc_id,
            fb_id,
            crtc_x,
            crtc_y,
            width,
            height,
            false,
            block_for_fb_release,
        )?;

        if let Some(new_image) = new_image {
            let old = {
                let cursor = self
                    .outputs
                    .get_mut(name)
                    .and_then(|o| o.cursor_mut())
                    .context("missing cursor pipeline after commit")?;
                cursor.current.replace(new_image)
            };
            if let Some(old) = old {
                self.release_scanout_buffer(old);
            }
        }

        if let Some(cursor) = self.outputs.get_mut(name).and_then(|o| o.cursor_mut()) {
            cursor.geometry = PlaneGeometry::cursor(crtc_x, crtc_y, width, height);
        }
        Ok(())
    }

    fn hw_cursor_image_pixels(&self) -> Option<(i32, i32, Vec<u8>, u32, u32)> {
        let default_owned;
        let frame = match self.cursor_state.draw_ref() {
            CursorDraw::Hidden => return None,
            CursorDraw::Default => {
                default_owned = crate::default_cursor::default_cursor_frame();
                &default_owned
            }
            CursorDraw::Client(frame) => frame,
        };
        if frame.dmabuf.is_some() {
            return None;
        }
        if frame.buffer_scale.max(1) != 1 {
            return None;
        }
        if BufferTransform::from_raw(frame.buffer_transform) != Some(BufferTransform::Normal) {
            return None;
        }
        let width = frame.width as u32;
        let height = frame.height as u32;
        if width == 0 || height == 0 || width > HW_CURSOR_MAX_SIZE || height > HW_CURSOR_MAX_SIZE {
            return None;
        }
        let pixels = prepare_cursor_argb_pixels(frame)?;
        Some((frame.hotspot_x, frame.hotspot_y, pixels, width, height))
    }

    fn create_hw_cursor_fb(
        &mut self,
        drm_path: &Path,
        pixels: &[u8],
        width: u32,
        height: u32,
    ) -> anyhow::Result<ScanoutBuffer> {
        let fourcc = DRM_FORMAT_ARGB8888;
        let format = vk::Format::B8G8R8A8_UNORM;
        let drm_device = self
            .drm_devices
            .opened()
            .get(drm_path)
            .with_context(|| format!("DRM device {} is not open", drm_path.display()))?;
        let vulkan = self
            .vulkan
            .as_mut()
            .context("Vulkan missing for cursor FB upload")?;

        let mut buffer = self.scanout_pool.acquire(
            vulkan,
            &drm_path.to_path_buf(),
            drm_device.fd(),
            width,
            height,
            format,
            fourcc,
        )?;
        self.wait_scanout_gpu(&mut buffer)?;
        let vulkan = self
            .vulkan
            .as_mut()
            .context("Vulkan missing for cursor FB upload")?;
        upload_bgra_to_image(vulkan, &buffer.dma_image, pixels, width, height)?;
        buffer.fresh = false;
        buffer.content_serial = 0;
        buffer.content_owner = NO_CONTENT_OWNER;
        Ok(buffer)
    }

    fn wait_for_connector_flip(&mut self, connector_name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.outputs.contains_key(connector_name),
            "Missing output while waiting for flip"
        );

        for _ in 0..1_000 {
            if !self
                .outputs
                .get(connector_name)
                .is_some_and(|output| output.primary_flip_busy())
            {
                return Ok(());
            }

            let fds: Vec<RawFd> = self
                .drm_devices
                .opened()
                .values()
                .map(|device| device.fd().as_raw_fd())
                .collect();
            for fd in fds {
                dispatch_drm_events(fd)?;
            }
            let completed = self.flip_events.drain();
            if completed.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            for flip in completed {
                let _ = self.retire_page_flip(flip.crtc_id)?;
            }
        }

        anyhow::bail!("Timed out waiting for page-flip on {connector_name}")
    }

    fn resolved_render_device_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.render_device {
            if self.drm_devices.opened().contains_key(path) {
                return Some(path.clone());
            }
            warn!(
                "Configured render device {} is not open; falling back to auto",
                path.display()
            );
        }
        self.auto_render_device_path()
    }

    fn auto_render_device_path(&self) -> Option<PathBuf> {
        let mut best: Option<(PathBuf, i32)> = None;
        for (path, device) in self.drm_devices.opened() {
            let connected = device.connectors().iter().any(|c| c.connected);
            let mut score = if connected { 1000 } else { 0 };
            // Prefer lower card numbers slightly as a stable tie-break.
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if let Some(num) = name
                    .strip_prefix("card")
                    .and_then(|s| s.parse::<i32>().ok())
                {
                    score -= num;
                }
            }
            if best
                .as_ref()
                .is_none_or(|(_, best_score)| score > *best_score)
            {
                best = Some((path.clone(), score));
            }
        }
        best.map(|(path, _)| path)
    }

    /// Ensure Vulkan is ready for presentation.
    ///
    /// Prefers a seat-opened DRM primary node when available; otherwise initializes
    /// Vulkan without a preferred path for virtual-only presentation.
    fn ensure_vulkan_ready(
        &mut self,
        event_loop: Option<&mut EventLoop>,
    ) -> anyhow::Result<bool> {
        if let Some(render_path) = self.resolved_render_device_path() {
            debug!("Using render device {}", render_path.display());
            self.ensure_vulkan(Some(&render_path), event_loop)?;
            return Ok(true);
        }
        if !self.virtual_outputs.is_empty() {
            self.ensure_vulkan(None, event_loop)?;
            return Ok(true);
        }
        warn!("No render device or virtual outputs available; skipping presentation");
        Ok(false)
    }

    fn ensure_vulkan(
        &mut self,
        preferred_drm_path: Option<&Path>,
        event_loop: Option<&mut EventLoop>,
    ) -> anyhow::Result<()> {
        let needs_recreate = match &self.vulkan {
            None => true,
            Some(vk) => match (preferred_drm_path, vk.drm_device_path()) {
                (Some(preferred), Some(selected)) => selected != preferred,
                // Keep an existing context when switching to virtual-only (no preferred path).
                (None, _) => false,
                // Prefer recreating when a preferred DRM path becomes available.
                (Some(_), None) => true,
            },
        };

        if needs_recreate {
            self.drain_scanouts(event_loop);
            self.invalidate_surface_textures();
            match preferred_drm_path {
                Some(path) => info!("Initializing Vulkan for DRM device {}", path.display()),
                None => info!("Initializing Vulkan for virtual outputs (no DRM master)"),
            }
            self.vulkan = Some(VulkanContext::new(preferred_drm_path)?);
        }

        Ok(())
    }

    /// Recreate Vulkan even when an existing context matches `preferred_drm_path`.
    ///
    /// Used after device-lost teardown where GPU objects were already dropped and
    /// DRM output identity must be preserved (no full `drain_scanouts`).
    fn ensure_vulkan_forced(&mut self, preferred_drm_path: Option<&Path>) -> anyhow::Result<()> {
        if self.vulkan.is_some() {
            self.gpu.clear(self.vulkan.as_mut());
            self.vulkan = None;
        }
        match preferred_drm_path {
            Some(path) => info!(
                "Force-initializing Vulkan for DRM device {}",
                path.display()
            ),
            None => info!("Force-initializing Vulkan (no preferred DRM path)"),
        }
        self.vulkan = Some(VulkanContext::new(preferred_drm_path)?);
        Ok(())
    }
}

/// Origin of a single identity fullscreen view, or `(0, 0)` when there are no views.
///
/// Returns `None` when views are non-identity (scaled, multi-view, or partial dest),
/// which requires a full scanout redraw because global damage is not output-local.
fn identity_fullscreen_view_origin(
    views: &[View],
    output_width: u32,
    output_height: u32,
) -> Option<(i32, i32)> {
    if views.is_empty() {
        return Some((0, 0));
    }
    if views.len() != 1 {
        return None;
    }
    let view = &views[0];
    let (sx, sy, sw, sh) = view.source;
    let (dx, dy, dw, dh) = view.dest;
    if dx == 0
        && dy == 0
        && dw == output_width as i32
        && dh == output_height as i32
        && sw == dw
        && sh == dh
    {
        Some((sx, sy))
    } else {
        None
    }
}

fn pointer_to_output_local(
    views: &[View],
    pointer_x: i32,
    pointer_y: i32,
    mode_w: u32,
    mode_h: u32,
) -> (i32, i32) {
    if let Some((sx, sy)) = identity_fullscreen_view_origin(views, mode_w, mode_h) {
        return (pointer_x - sx, pointer_y - sy);
    }
    if views.is_empty() {
        return (pointer_x, pointer_y);
    }
    let (x, y) = lumalla_shared::map_source_to_dest(views, pointer_x as f64, pointer_y as f64);
    (x.round() as i32, y.round() as i32)
}

/// Convert cursor SHM pixels to opaque-capable BGRA for DRM AR24 / Vulkan B8G8R8A8.
fn prepare_cursor_argb_pixels(frame: &CursorFrame) -> Option<Vec<u8>> {
    let row_bytes = frame.width.checked_mul(4)?;
    if frame.stride < row_bytes {
        return None;
    }
    let needed = frame.stride.checked_mul(frame.height)?;
    if frame.pixels.len() < needed {
        return None;
    }
    let force_opaque = frame.format == WL_SHM_FORMAT_XRGB8888;
    let mut out = Vec::with_capacity(frame.width * frame.height * 4);
    for y in 0..frame.height {
        let row = y * frame.stride;
        for x in 0..frame.width {
            let i = row + x * 4;
            let mut px = [
                frame.pixels[i],
                frame.pixels[i + 1],
                frame.pixels[i + 2],
                frame.pixels[i + 3],
            ];
            if force_opaque {
                px[3] = 255;
            }
            out.extend_from_slice(&px);
        }
    }
    Some(out)
}

fn translate_damage_list(damage: &[DamageRect], dx: i32, dy: i32) -> Vec<DamageRect> {
    damage
        .iter()
        .copied()
        .map(|rect| DamageRect {
            x: rect.x + dx,
            y: rect.y + dy,
            width: rect.width,
            height: rect.height,
        })
        .collect()
}

struct CaptureRegion {
    name: String,
    fb_x: u32,
    fb_y: u32,
    fb_w: u32,
    fb_h: u32,
    dest_x: u32,
    dest_y: u32,
    logical_w: u32,
    logical_h: u32,
}

impl CaptureRegion {
    fn from_output_views(output: &Output, x: i32, y: i32, width: i32, height: i32) -> Vec<Self> {
        let scale = output.scale.max(1);
        let mut regions = Vec::new();
        for view in &output.views {
            let (sx, sy, sw, sh) = view.source;
            if sw <= 0 || sh <= 0 {
                continue;
            }
            let ix0 = x.max(sx);
            let iy0 = y.max(sy);
            let ix1 = (x + width).min(sx + sw);
            let iy1 = (y + height).min(sy + sh);
            if ix0 >= ix1 || iy0 >= iy1 {
                continue;
            }
            let mapped = map_rect_through_view(
                view,
                [
                    ix0 as f32,
                    iy0 as f32,
                    (ix1 - ix0) as f32,
                    (iy1 - iy0) as f32,
                ],
            );
            if mapped[2] <= 0.0 || mapped[3] <= 0.0 {
                continue;
            }
            let fb_x = (mapped[0] * scale as f32).round().max(0.0) as u32;
            let fb_y = (mapped[1] * scale as f32).round().max(0.0) as u32;
            let fb_w = (mapped[2] * scale as f32).round().max(1.0) as u32;
            let fb_h = (mapped[3] * scale as f32).round().max(1.0) as u32;
            regions.push(Self {
                name: output.name.clone(),
                fb_x,
                fb_y,
                fb_w,
                fb_h,
                dest_x: (ix0 - x) as u32,
                dest_y: (iy0 - y) as u32,
                logical_w: (ix1 - ix0) as u32,
                logical_h: (iy1 - iy0) as u32,
            });
        }
        regions
    }
}

/// Nearest-neighbor blit from a BGRA/RGBA GPU download into an RGBA destination.
fn blit_bgra_to_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    format: vk::Format,
    dest: &mut [u8],
    dest_w: u32,
    dest_h: u32,
    dest_x: u32,
    dest_y: u32,
    dest_region_w: u32,
    dest_region_h: u32,
) -> anyhow::Result<()> {
    let src_stride = (src_w as usize)
        .checked_mul(4)
        .context("source stride overflow")?;
    anyhow::ensure!(
        src.len() >= src_stride.saturating_mul(src_h as usize),
        "source buffer too small for {}x{}",
        src_w,
        src_h
    );
    anyhow::ensure!(
        dest_x.saturating_add(dest_region_w) <= dest_w
            && dest_y.saturating_add(dest_region_h) <= dest_h,
        "destination region out of bounds"
    );

    let swap_rb = matches!(
        format,
        vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
    );

    for dy in 0..dest_region_h {
        let sy = if dest_region_h == src_h {
            dy
        } else {
            dy * src_h / dest_region_h
        };
        for dx in 0..dest_region_w {
            let sx = if dest_region_w == src_w {
                dx
            } else {
                dx * src_w / dest_region_w
            };
            let si = (sy as usize) * src_stride + (sx as usize) * 4;
            let di = (((dest_y + dy) as usize) * (dest_w as usize) + ((dest_x + dx) as usize)) * 4;
            if swap_rb {
                dest[di] = src[si + 2];
                dest[di + 1] = src[si + 1];
                dest[di + 2] = src[si];
                dest[di + 3] = src[si + 3];
            } else {
                dest[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct PhysicalPresent {
    drm_path: PathBuf,
    output: ConnectedOutput,
}

#[derive(Clone)]
struct PresentTarget {
    name: String,
    width: u32,
    height: u32,
    refresh_mhz: i32,
    /// `None` for virtual outputs (no KMS).
    physical: Option<PhysicalPresent>,
}

impl RendererState {
    pub fn udev_monitor_fd(&self) -> RawFd {
        self.drm_devices.monitor_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene_backing::{composite_cursor_into, composite_surface_full};

    #[test]
    fn fresh_renderer_reports_running_gpu_health() {
        let state = RendererState::new().unwrap();
        assert!(!state.presents_halted());
        assert_eq!(state.transient_present_failure_count(), 0);
        assert_eq!(state.gpu_health_summary(), "gpu=running");
        assert!(matches!(state.present_guard(), PresentGuard::Running));
    }

    fn frame() -> SurfaceFrame {
        SurfaceFrame {
            owner_id: 1,
            surface_id: 2,
            buffer_id: 3,
            pixels: Rc::new(vec![0; 16]),
            width: 2,
            height: 2,
            stride: 8,
            format: 0,
            x: 0,
            y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            surface_width: 2,
            surface_height: 2,
            viewport_src: None,
            dmabuf: None,
            damage: None,
            buffer_damage: None,
            full_surface: true,
        }
    }

    #[test]
    fn accumulates_disjoint_buffer_damage_across_commits() {
        let mut state = RendererState::new().unwrap();
        let key = (1, 2);
        let mut first = frame();
        first.full_surface = false;
        first.buffer_damage = Some(DamageRect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        });
        state.set_surface_frame(first).unwrap();

        let mut second = frame();
        second.buffer_id = 4;
        second.full_surface = false;
        second.buffer_damage = Some(DamageRect {
            x: 8,
            y: 0,
            width: 4,
            height: 4,
        });
        state.set_surface_frame(second).unwrap();

        let accumulated = state
            .pending_surface_buffer_damage
            .get(&key)
            .expect("buffer damage should accumulate per surface");
        assert_eq!(accumulated.x, 0);
        assert_eq!(accumulated.width, 12);
    }

    #[test]
    fn authoritative_scene_sync_reorders_and_moves_existing_frames() {
        let mut state = RendererState::new().unwrap();
        let first = frame();
        let mut second = frame();
        second.surface_id = 3;
        second.buffer_id = 4;
        state.set_surface_frame(first).unwrap();
        state.set_surface_frame(second).unwrap();

        state.sync_surface_scene(&[(1, 3, 40, 50, false), (1, 2, 10, 20, true)]);

        assert_eq!(state.surface_order, vec![(1, 3), (1, 2)]);
        assert!(state.cover_surface_keys.contains(&(1, 2)));
        assert!(!state.cover_surface_keys.contains(&(1, 3)));
        assert_eq!(
            (
                state.surface_frames[&(1, 3)].x,
                state.surface_frames[&(1, 3)].y
            ),
            (40, 50)
        );
        assert_eq!(
            (
                state.surface_frames[&(1, 2)].x,
                state.surface_frames[&(1, 2)].y
            ),
            (10, 20)
        );
        assert!(state.pending_full_redraw);
    }

    #[test]
    fn authoritative_scene_sync_removes_invisible_frames() {
        let mut state = RendererState::new().unwrap();
        state.set_surface_frame(frame()).unwrap();
        // Must enter desktop order before empty sync can GC the frame.
        state.sync_surface_scene(&[(1, 2, 0, 0, false)]);
        state.sync_surface_scene(&[]);
        assert!(state.surface_frames.is_empty());
        assert!(state.surface_order.is_empty());
        assert!(state.cover_surface_keys.is_empty());
    }

    #[test]
    fn layer_and_desktop_scene_sync_are_order_independent() {
        let mut state = RendererState::new().unwrap();
        let mut layer = frame();
        layer.surface_id = 9;
        layer.buffer_id = 9;
        state.set_surface_frame(layer).unwrap();
        state.set_surface_frame(frame()).unwrap();

        // Layer-first then desktop (and the reverse) must both keep layer frames.
        state.sync_output_layer_scenes(&[("HDMI-A-1".into(), vec![(1, 9, 0, 0, 2)])]);
        state.sync_surface_scene(&[(1, 2, 10, 20, false)]);

        assert!(state.layer_surface_keys.contains(&(1, 9)));
        assert!(state.surface_frames.contains_key(&(1, 9)));
        assert!(!state.surface_order.contains(&(1, 9)));
        assert_eq!(state.surface_order, vec![(1, 2)]);
        assert_eq!(state.output_layer_scenes["HDMI-A-1"], vec![(1, 9, 0, 0, 2)]);

        // Desktop-first then layer.
        let mut state = RendererState::new().unwrap();
        let mut layer = frame();
        layer.surface_id = 9;
        layer.buffer_id = 9;
        state.set_surface_frame(layer).unwrap();
        state.set_surface_frame(frame()).unwrap();
        state.sync_surface_scene(&[(1, 2, 10, 20, false)]);
        state.sync_output_layer_scenes(&[("HDMI-A-1".into(), vec![(1, 9, 0, 0, 2)])]);
        assert!(state.surface_frames.contains_key(&(1, 9)));
        assert_eq!(state.surface_order, vec![(1, 2)]);
    }

    #[test]
    fn validates_surface_frame_layout() {
        assert!(frame().validate().is_ok());

        let mut truncated = frame();
        Rc::make_mut(&mut truncated.pixels).pop();
        assert!(truncated.validate().is_err());

        let mut short_stride = frame();
        short_stride.stride = 4;
        assert!(short_stride.validate().is_err());

        let mut unknown_format = frame();
        unknown_format.format = 0xdead_beef;
        assert!(unknown_format.validate().is_err());
    }

    #[test]
    fn composites_xrgb_at_origin_with_clear() {
        let frame = SurfaceFrame {
            owner_id: 1,
            surface_id: 2,
            buffer_id: 3,
            pixels: Rc::new(vec![1, 2, 3, 0, 4, 5, 6, 0]),
            width: 2,
            height: 1,
            stride: 8,
            format: WL_SHM_FORMAT_XRGB8888,
            x: 0,
            y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            surface_width: 2,
            surface_height: 1,
            viewport_src: None,
            dmabuf: None,
            damage: None,
            buffer_damage: None,
            full_surface: true,
        };

        let upload = composite_surface_full(&[&frame], 3, 1, [0.0, 0.0, 0.0, 1.0]).unwrap();
        assert_eq!(upload.len(), 3 * 1 * 4);
        assert_eq!(upload, vec![1, 2, 3, 255, 4, 5, 6, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn composites_frame_at_offset() {
        let frame = SurfaceFrame {
            pixels: Rc::new(vec![9, 8, 7, 6]),
            width: 1,
            height: 1,
            stride: 4,
            format: WL_SHM_FORMAT_ARGB8888,
            x: 1,
            y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            surface_width: 1,
            surface_height: 1,
            damage: None,
            full_surface: true,
            ..frame()
        };
        let upload = composite_surface_full(&[&frame], 2, 1, [0.0, 0.0, 0.0, 1.0]).unwrap();
        assert_eq!(upload, vec![0, 0, 0, 255, 9, 8, 7, 255]);
    }

    #[test]
    fn composites_cursor_with_hotspot() {
        let cursor = CursorFrame {
            owner_id: 1,
            surface_id: 3,
            buffer_id: 4,
            pixels: Rc::new(vec![10, 20, 30, 255]),
            width: 1,
            height: 1,
            stride: 4,
            format: WL_SHM_FORMAT_ARGB8888,
            hotspot_x: 0,
            hotspot_y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            dmabuf: None,
        };
        let mut upload = composite_surface_full(&[], 2, 1, [0.0, 0.0, 0.0, 1.0]).unwrap();
        composite_cursor_into(&mut upload, 2, 1, &cursor, 1, 0).unwrap();
        assert_eq!(upload, vec![0, 0, 0, 255, 10, 20, 30, 255]);
    }

    #[test]
    fn identity_fullscreen_view_at_origin() {
        let views = [View {
            name: "main".into(),
            source: (0, 0, 1920, 1080),
            dest: (0, 0, 1920, 1080),
        }];
        assert_eq!(
            identity_fullscreen_view_origin(&views, 1920, 1080),
            Some((0, 0))
        );
    }

    #[test]
    fn identity_fullscreen_view_rejects_scale() {
        let views = [View {
            name: "main".into(),
            source: (0, 0, 3840, 2160),
            dest: (0, 0, 1920, 1080),
        }];
        assert_eq!(identity_fullscreen_view_origin(&views, 1920, 1080), None);
    }

    #[test]
    fn translate_damage_shifts_rects() {
        let damage = [DamageRect {
            x: 100,
            y: 50,
            width: 10,
            height: 20,
        }];
        let shifted = translate_damage_list(&damage, -100, -50);
        assert_eq!(shifted[0].x, 0);
        assert_eq!(shifted[0].y, 0);
        assert_eq!(shifted[0].width, 10);
        assert_eq!(shifted[0].height, 20);
    }

    #[test]
    fn prepare_cursor_argb_forces_xrgb_opaque() {
        let frame = CursorFrame {
            owner_id: 1,
            surface_id: 1,
            buffer_id: 1,
            pixels: Rc::new(vec![10, 20, 30, 0, 40, 50, 60, 128]),
            width: 2,
            height: 1,
            stride: 8,
            format: WL_SHM_FORMAT_XRGB8888,
            hotspot_x: 0,
            hotspot_y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            dmabuf: None,
        };
        let pixels = prepare_cursor_argb_pixels(&frame).unwrap();
        assert_eq!(pixels, vec![10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn prepare_cursor_argb_rejects_truncated_pixels() {
        let frame = CursorFrame {
            owner_id: 1,
            surface_id: 1,
            buffer_id: 1,
            pixels: Rc::new(vec![0; 4]),
            width: 2,
            height: 2,
            stride: 8,
            format: WL_SHM_FORMAT_ARGB8888,
            hotspot_x: 0,
            hotspot_y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            dmabuf: None,
        };
        assert!(prepare_cursor_argb_pixels(&frame).is_none());
    }

    #[test]
    fn pointer_to_output_local_subtracts_view_origin() {
        let views = [View {
            name: "main".into(),
            source: (100, 200, 1920, 1080),
            dest: (0, 0, 1920, 1080),
        }];
        assert_eq!(
            pointer_to_output_local(&views, 150, 250, 1920, 1080),
            (50, 50)
        );
    }

    #[test]
    fn hw_cursor_pipeline_from_plane_info() {
        use crate::output::{DrmPlaneInfo, PlaneAtomicProps, PlaneKind, PlanePipeline};
        let info = DrmPlaneInfo {
            plane_id: 77,
            kind: PlaneKind::Cursor,
            possible_crtcs: 1,
            zpos: 255,
            zpos_mutable: false,
            props: PlaneAtomicProps {
                fb_id: 1,
                crtc_id: 2,
                src_x: 3,
                src_y: 4,
                src_w: 5,
                src_h: 6,
                crtc_x: 7,
                crtc_y: 8,
                crtc_w: 9,
                crtc_h: 10,
                zpos: Some(11),
            },
            formats: vec![DRM_FORMAT_ARGB8888],
        };
        let pipe = PlanePipeline::hw_cursor(&info);
        assert!(pipe.is_hw_cursor());
        assert_eq!(pipe.plane_id, 77);
        assert!(!PlanePipeline::software_cursor().is_hw_cursor());
    }

    #[test]
    fn cursor_crtc_position_applies_hotspot() {
        let hotspot_x = 4;
        let hotspot_y = 6;
        let local = (100, 200);
        let crtc_x = local.0 - hotspot_x;
        let crtc_y = local.1 - hotspot_y;
        assert_eq!((crtc_x, crtc_y), (96, 194));
    }

    #[test]
    fn dmabuf_release_is_ready_when_no_gpu_work_in_flight() {
        let mut state = RendererState::new().unwrap();
        assert_eq!(
            state.schedule_dmabuf_release_inner(1, 10),
            DmabufReleaseSchedule::ReadyNow
        );
        assert!(state.take_ready_dmabuf_releases_inner().is_empty());
    }

    #[test]
    fn dmabuf_release_waits_for_in_flight_epochs() {
        let mut state = RendererState::new().unwrap();
        let epoch = state.gpu.surface_textures.begin_submit();
        assert_eq!(
            state.schedule_dmabuf_release_inner(1, 10),
            DmabufReleaseSchedule::Deferred
        );
        assert!(state.take_ready_dmabuf_releases_inner().is_empty());

        state.gpu.surface_textures.complete_submit(epoch);
        assert_eq!(state.take_ready_dmabuf_releases_inner(), vec![(1, 10)]);
    }

    #[test]
    fn flush_retired_textures_does_not_drop_open_submit_epochs() {
        // Regression: retain_in_flight used to prune epochs that were not yet
        // parked on an output/screencast slot (e.g. local ScanoutBuffer), which
        // freed descriptor sets still sampled by the in-flight submit.
        let mut state = RendererState::new().unwrap();
        let epoch = state.gpu.surface_textures.begin_submit();
        state.flush_retired_textures().unwrap();
        assert!(
            state
                .gpu
                .surface_textures
                .snapshot_in_flight_epochs()
                .contains(&epoch),
            "open epochs must survive flush_retired_textures"
        );
        state.gpu.surface_textures.complete_submit(epoch);
    }

    #[test]
    fn dmabuf_release_cancel_drops_pending() {
        let mut state = RendererState::new().unwrap();
        let epoch = state.gpu.surface_textures.begin_submit();
        assert_eq!(
            state.schedule_dmabuf_release_inner(1, 10),
            DmabufReleaseSchedule::Deferred
        );
        state.cancel_dmabuf_release_inner(1, 10);
        state.gpu.surface_textures.complete_submit(epoch);
        assert!(state.take_ready_dmabuf_releases_inner().is_empty());
    }

    #[test]
    fn dmabuf_rehold_via_submit_cancels_deferred_release() {
        use lumalla_shared::SurfaceDmabuf;

        let mut state = RendererState::new().unwrap();
        let epoch = state.gpu.surface_textures.begin_submit();
        assert_eq!(
            state.schedule_dmabuf_release_inner(1, 10),
            DmabufReleaseSchedule::Deferred
        );

        let raw = unsafe {
            libc::memfd_create(c"lumalla-dmabuf-release-test".as_ptr(), libc::MFD_CLOEXEC)
        };
        assert!(raw >= 0, "memfd_create failed");
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let submit = SurfaceSubmit {
            owner_id: 1,
            surface_id: 2,
            buffer_id: 10,
            pixels: Rc::new(Vec::new()),
            width: 1,
            height: 1,
            stride: 4,
            format: 0,
            x: 0,
            y: 0,
            buffer_scale: 1,
            buffer_transform: 0,
            surface_width: 1,
            surface_height: 1,
            viewport_src: None,
            dmabuf: Some(SurfaceDmabuf {
                buffer_id: 10,
                fd,
                drm_fourcc: 0x34325258,
                offset: 0,
                modifier: 0,
            }),
            damage: None,
            buffer_damage: None,
            full_surface: true,
            role: SurfaceSubmitRole::Content,
        };
        RenderSink::submit_surface(&mut state, submit).unwrap();
        state.gpu.surface_textures.complete_submit(epoch);
        assert!(state.take_ready_dmabuf_releases_inner().is_empty());
    }
}
