//! Framebuffer management

use std::rc::Rc;

use anyhow::Context;
use ash::vk;
use log::debug;

use super::{Device, DeviceRef, DmaBufImage, Image, RenderPass};

/// Represents a Vulkan framebuffer.
///
/// A framebuffer wraps one or more image views and defines the render target
/// for a render pass. It specifies which images will be written to during rendering.
pub struct Framebuffer {
    /// The Vulkan framebuffer handle
    handle: vk::Framebuffer,
    /// The extent (width, height) of the framebuffer
    extent: vk::Extent2D,
    /// The device that owns this framebuffer
    device: DeviceRef,
    /// Keeps the attachment view alive for as long as this framebuffer references it.
    attachment: Option<Rc<DmaBufImage>>,
}

impl Framebuffer {
    /// Creates a new framebuffer from a render pass and color attachment image.
    ///
    /// The framebuffer will use the provided image as the color attachment.
    /// The image's extent must match the render pass requirements.
    pub fn new(
        device: &Device,
        render_pass: &RenderPass,
        color_attachment: &Image,
    ) -> anyhow::Result<Self> {
        Self::from_view(
            device,
            render_pass,
            color_attachment.view(),
            color_attachment.extent(),
        )
    }

    /// Creates a framebuffer that owns a share of its DMA-BUF color attachment.
    ///
    /// The image cannot be destroyed before this framebuffer, regardless of the
    /// order in which their owners drop them.
    pub fn for_dma_image(
        device: &Device,
        render_pass: &RenderPass,
        image: Rc<DmaBufImage>,
    ) -> anyhow::Result<Self> {
        let mut framebuffer = Self::from_view(device, render_pass, image.view(), image.extent())?;
        framebuffer.attachment = Some(image);
        Ok(framebuffer)
    }

    /// Creates a framebuffer from an existing image view and extent.
    ///
    /// The caller must keep `image_view` alive for the framebuffer's lifetime;
    /// prefer [`Self::for_dma_image`] where possible.
    pub fn from_view(
        device: &Device,
        render_pass: &RenderPass,
        image_view: vk::ImageView,
        extent: vk::Extent2D,
    ) -> anyhow::Result<Self> {
        let attachments = [image_view];

        let create_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass.handle())
            .attachments(&attachments)
            .width(extent.width)
            .height(extent.height)
            .layers(1);

        let handle = unsafe { device.handle().create_framebuffer(&create_info, None) }
            .context("Failed to create framebuffer")?;

        debug!("Created framebuffer: {}x{}", extent.width, extent.height);

        Ok(Self {
            handle,
            extent,
            device: device.retain(),
            attachment: None,
        })
    }

    /// Returns the framebuffer handle.
    pub fn handle(&self) -> vk::Framebuffer {
        self.handle
    }

    /// Returns the framebuffer extent (width, height).
    pub fn extent(&self) -> vk::Extent2D {
        self.extent
    }

    /// The DMA-BUF attachment owned by this framebuffer, if any.
    pub fn attachment(&self) -> Option<&Rc<DmaBufImage>> {
        self.attachment.as_ref()
    }

    pub(crate) fn device_ref(&self) -> &DeviceRef {
        &self.device
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_framebuffer(self.handle, None);
        }
        debug!("Destroyed framebuffer");
    }
}
