//! Reusable scanout buffers: Vulkan images (optionally exported as DRM FBs).

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};

use anyhow::Context;
use ash::vk;

use crate::drm::DrmFramebuffer;
use crate::vulkan::{DmaBufImage, Framebuffer, VulkanContext};

/// Pool capacity per `(drm device, width, height, fourcc)` tuple.
const POOL_MAX_PER_KEY: usize = 3;

/// Sentinel path key for virtual (non-KMS) scanout buffers.
pub(crate) const VIRTUAL_SCANOUT_PATH: &str = "virtual";

/// `content_owner` of a buffer not last filled by any output.
pub(crate) const NO_CONTENT_OWNER: u64 = 0;

/// Age of `buffer`'s contents as seen by `owner` about to present `next_serial`.
///
/// Pool buffers are shared across outputs (and output re-creations) with the same
/// key, so serials are only comparable when `owner` itself last filled the buffer.
/// `None` means the contents are unknown and the caller must fully redraw.
pub(crate) fn scanout_buffer_age(
    fresh: bool,
    content_owner: u64,
    content_serial: u64,
    owner: u64,
    next_serial: u64,
) -> Option<u64> {
    if fresh || content_serial == 0 || owner == NO_CONTENT_OWNER || content_owner != owner {
        return None;
    }
    Some(next_serial.wrapping_sub(content_serial))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ScanoutBufferKey {
    pub drm_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
}

/// A scanout target with persistent Vulkan resources, and an optional DRM FB for KMS.
///
/// Vulkan requires `VkFramebuffer` to be destroyed before the `VkImageView` it
/// references, and GPU work must finish before either. [`Drop`] tears fields down
/// in that order via [`ManuallyDrop`] — do not rely on declaration order.
pub(crate) struct ScanoutBuffer {
    pub key: ScanoutBufferKey,
    /// Present for physical/KMS outputs; `None` for virtual outputs.
    pub drm_fb: ManuallyDrop<Option<DrmFramebuffer>>,
    pub dma_image: ManuallyDrop<DmaBufImage>,
    pub framebuffer: ManuallyDrop<Framebuffer>,
    /// True until the first GPU upload fills the buffer.
    pub fresh: bool,
    /// Present serial last written into this buffer (`0` = never filled).
    pub content_serial: u64,
    /// [`crate::output::OutputState::content_owner`] that wrote `content_serial`.
    pub content_owner: u64,
    /// GPU work that must finish before flip or reuse.
    pub gpu_pending: ManuallyDrop<Option<crate::vulkan::PendingGpuSubmit>>,
}

impl ScanoutBuffer {
    pub fn drm_fb_id(&self) -> Option<u32> {
        self.drm_fb.as_ref().map(|fb| fb.id())
    }
}

impl Drop for ScanoutBuffer {
    fn drop(&mut self) {
        // SAFETY: each ManuallyDrop field is dropped exactly once here and not
        // touched afterward. Order matters for Vulkan object lifetimes:
        // pending GPU work → framebuffer → DRM FB → image/view/memory.
        unsafe {
            ManuallyDrop::drop(&mut self.gpu_pending);
            ManuallyDrop::drop(&mut self.framebuffer);
            ManuallyDrop::drop(&mut self.drm_fb);
            ManuallyDrop::drop(&mut self.dma_image);
        }
    }
}

pub(crate) struct ScanoutBufferPool {
    free: HashMap<ScanoutBufferKey, Vec<ScanoutBuffer>>,
}

impl ScanoutBufferPool {
    pub fn new() -> Self {
        Self {
            free: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.free.clear();
    }

    pub fn acquire(
        &mut self,
        vulkan: &mut VulkanContext,
        drm_path: &PathBuf,
        drm_fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        format: vk::Format,
        fourcc: u32,
    ) -> anyhow::Result<ScanoutBuffer> {
        let key = ScanoutBufferKey {
            drm_path: drm_path.clone(),
            width,
            height,
            fourcc,
        };
        if let Some(buffer) = self.free.get_mut(&key).and_then(|free| free.pop()) {
            // Caller must finish any leftover `gpu_pending` before reuse so texture
            // retirement tracking stays accurate on RendererState.
            let _ = vulkan;
            return Ok(buffer);
        }
        create_kms_scanout_buffer(vulkan, drm_path, drm_fd, width, height, format, fourcc)
    }

    /// Acquire a Vulkan-only scanout buffer (no DMA-BUF export / DRM FB).
    pub fn acquire_virtual(
        &mut self,
        vulkan: &mut VulkanContext,
        width: u32,
        height: u32,
        format: vk::Format,
        fourcc: u32,
    ) -> anyhow::Result<ScanoutBuffer> {
        let key = ScanoutBufferKey {
            drm_path: PathBuf::from(VIRTUAL_SCANOUT_PATH),
            width,
            height,
            fourcc,
        };
        if let Some(buffer) = self.free.get_mut(&key).and_then(|free| free.pop()) {
            let _ = vulkan;
            return Ok(buffer);
        }
        create_virtual_scanout_buffer(vulkan, width, height, format, fourcc)
    }

    pub fn release(&mut self, buffer: ScanoutBuffer) {
        let key = buffer.key.clone();
        let entry = self.free.entry(key).or_default();
        if entry.len() < POOL_MAX_PER_KEY {
            entry.push(buffer);
        }
    }
}

fn create_image_and_framebuffer(
    vulkan: &mut VulkanContext,
    width: u32,
    height: u32,
    format: vk::Format,
) -> anyhow::Result<(DmaBufImage, Framebuffer)> {
    let dma_image = DmaBufImage::allocate(
        vulkan.device(),
        vulkan.physical_device(),
        width,
        height,
        format,
    )
    .context("Failed to allocate exportable scanout image")?;

    vulkan.ensure_scanout_render_pass()?;
    let render_pass = vulkan.scanout_render_pass()?;
    let device = vulkan.device();
    let framebuffer =
        Framebuffer::from_view(device, render_pass, dma_image.view(), dma_image.extent())
            .context("Failed to create scanout framebuffer")?;
    Ok((dma_image, framebuffer))
}

fn create_kms_scanout_buffer(
    vulkan: &mut VulkanContext,
    drm_path: &Path,
    drm_fd: BorrowedFd<'_>,
    width: u32,
    height: u32,
    format: vk::Format,
    fourcc: u32,
) -> anyhow::Result<ScanoutBuffer> {
    let (dma_image, framebuffer) = create_image_and_framebuffer(vulkan, width, height, format)?;

    let dma_buf = dma_image
        .export_dma_buf()
        .context("Failed to export DMA-BUF for scanout")?;

    let drm_fb = DrmFramebuffer::from_dma_buf(
        drm_fd,
        dma_buf.as_fd(),
        width,
        height,
        dma_image.stride(),
        dma_image.offset(),
        dma_image.modifier(),
        fourcc,
    )
    .context("Failed to import DMA-BUF as DRM framebuffer")?;

    Ok(ScanoutBuffer {
        key: ScanoutBufferKey {
            drm_path: drm_path.to_path_buf(),
            width,
            height,
            fourcc,
        },
        drm_fb: ManuallyDrop::new(Some(drm_fb)),
        dma_image: ManuallyDrop::new(dma_image),
        framebuffer: ManuallyDrop::new(framebuffer),
        fresh: true,
        content_serial: 0,
        content_owner: NO_CONTENT_OWNER,
        gpu_pending: ManuallyDrop::new(None),
    })
}

fn create_virtual_scanout_buffer(
    vulkan: &mut VulkanContext,
    width: u32,
    height: u32,
    format: vk::Format,
    fourcc: u32,
) -> anyhow::Result<ScanoutBuffer> {
    let (dma_image, framebuffer) = create_image_and_framebuffer(vulkan, width, height, format)?;
    Ok(ScanoutBuffer {
        key: ScanoutBufferKey {
            drm_path: PathBuf::from(VIRTUAL_SCANOUT_PATH),
            width,
            height,
            fourcc,
        },
        drm_fb: ManuallyDrop::new(None),
        dma_image: ManuallyDrop::new(dma_image),
        framebuffer: ManuallyDrop::new(framebuffer),
        fresh: true,
        content_serial: 0,
        content_owner: NO_CONTENT_OWNER,
        gpu_pending: ManuallyDrop::new(None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_keys_distinguish_drm_devices() {
        let a = ScanoutBufferKey {
            drm_path: PathBuf::from("/dev/dri/card0"),
            width: 1920,
            height: 1080,
            fourcc: 0x34325258,
        };
        let b = ScanoutBufferKey {
            drm_path: PathBuf::from("/dev/dri/card1"),
            width: 1920,
            height: 1080,
            fourcc: 0x34325258,
        };
        assert_ne!(a, b);
    }

    #[test]
    fn buffer_age_requires_same_content_owner() {
        assert_eq!(scanout_buffer_age(false, 7, 10, 7, 12), Some(2));
        // Another output (or a re-created one) with a lockstep serial.
        assert_eq!(scanout_buffer_age(false, 7, 10, 8, 11), None);
        // Output not created yet.
        assert_eq!(scanout_buffer_age(false, 7, 10, NO_CONTENT_OWNER, 11), None);
        assert_eq!(scanout_buffer_age(false, NO_CONTENT_OWNER, 0, 7, 1), None);
        assert_eq!(scanout_buffer_age(true, 7, 10, 7, 11), None);
    }
}
