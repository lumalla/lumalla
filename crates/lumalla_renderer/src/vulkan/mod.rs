//! Vulkan rendering backend for lumalla
//!
//! This module provides Vulkan-based rendering using the `ash` crate.

mod clear;
mod command;
mod descriptor;
mod device;
mod dma_buf;
mod download;
mod framebuffer;
mod gpu_compositor;
mod image;
mod instance;
mod memory;
mod owner;
mod physical_device;
mod pipeline;
mod render_pass;
mod sampler;
pub mod shaders;
mod staging;
mod sync;
mod upload;

pub use clear::clear_framebuffer_to_color;
pub use command::{CommandBufferRecorder, CommandPool};
pub use descriptor::{DescriptorAllocator, DescriptorPool, DescriptorSet, DescriptorSetLayout};
pub use device::Device;
pub use dma_buf::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR,
    DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, DmaBufImage, drm_fourcc_to_vulkan,
    query_exportable_format_modifiers, query_samplable_dmabuf_formats, vulkan_to_drm_fourcc,
};
pub use download::download_bgra_region;
pub use framebuffer::Framebuffer;
pub use gpu_compositor::{
    GpuCompositor, GpuWorkBatch, PendingGpuSubmit, SubmitEpoch, SurfaceTextureCache,
    blit_image_region,
    clear_dma_image_color, composite_layers_to_image, composite_to_scanout, copy_scanout_frame,
    map_rect_through_view, overlay_cursor_on_image,
};
pub use image::Image;
pub use instance::VulkanContext;
pub use memory::MemoryAllocator;
pub use owner::{DeviceRef, InstanceRef};
pub use physical_device::PhysicalDevice;
pub use pipeline::{GraphicsPipeline, GraphicsPipelineBuilder, ShaderModule};
pub use render_pass::RenderPass;
pub use sampler::Sampler;
pub use staging::{StagingBuffer, StagingBufferPool};
pub use sync::{Fence, Semaphore};
pub use upload::{UploadRegion, upload_bgra_regions_from_backing, upload_bgra_to_image};
