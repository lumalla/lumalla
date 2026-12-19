//! Logical device creation and management

use std::ffi::CStr;

use anyhow::Context;
use ash::vk;
use log::{debug, info};

use super::{DeviceRef, InstanceRef, PhysicalDevice};

/// Represents a Vulkan logical device and its queues.
///
/// The logical device is the primary interface for interacting with the GPU.
/// It holds the device handle and queue handles for submitting commands.
/// The logical device itself is destroyed when the last [`DeviceRef`] is dropped.
pub struct Device {
    /// The Vulkan logical device handle
    handle: DeviceRef,
    /// DMA-BUF export via `VK_KHR_external_memory_fd`
    external_memory_fd: ash::khr::external_memory_fd::Device,
    /// DRM modifier queries via `VK_EXT_image_drm_format_modifier`
    image_drm_format_modifier: ash::ext::image_drm_format_modifier::Device,
    /// The graphics queue
    graphics_queue: vk::Queue,
    /// The graphics queue family index
    graphics_queue_family: u32,
    /// Queue family that client DMA-BUFs are acquired from and released to.
    dmabuf_queue_family: u32,
}

impl Device {
    /// Creates a new logical device from the selected physical device.
    ///
    /// This sets up:
    /// - A logical device with required features
    /// - A graphics queue for rendering commands
    pub fn new(instance: &InstanceRef, physical_device: &PhysicalDevice) -> anyhow::Result<Self> {
        let graphics_queue_family = physical_device.graphics_queue_family();

        // Queue creation info - we only need one graphics queue for now
        let queue_priorities = [1.0_f32];
        let queue_create_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(graphics_queue_family)
            .queue_priorities(&queue_priorities)];

        // Query available device extensions
        let available_extensions =
            unsafe { instance.enumerate_device_extension_properties(physical_device.handle()) }
                .context("Failed to enumerate device extensions")?;

        let available_extension_names: Vec<&CStr> = available_extensions
            .iter()
            .filter_map(|ext| ext.extension_name_as_c_str().ok())
            .collect();

        debug!(
            "Available device extensions: {} total",
            available_extension_names.len()
        );

        // Extensions required for Vulkan → DMA-BUF → KMS scanout buffers.
        let required_extensions: &[&CStr] = &[
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
            ash::khr::bind_memory2::NAME,
            ash::khr::get_memory_requirements2::NAME,
        ];

        for &ext in required_extensions {
            if !available_extension_names.contains(&ext) {
                anyhow::bail!("Required Vulkan device extension not available: {ext:?}");
            }
        }

        let mut extensions_to_enable: Vec<&CStr> = required_extensions.to_vec();

        // Optional extensions useful for a Wayland compositor
        let optional_extensions: &[&CStr] = &[
            ash::khr::swapchain::NAME,
            ash::khr::timeline_semaphore::NAME,
            ash::khr::external_memory::NAME,
            ash::khr::external_semaphore::NAME,
            ash::khr::external_semaphore_fd::NAME,
            ash::ext::queue_family_foreign::NAME,
        ];

        for &ext in optional_extensions {
            if available_extension_names.contains(&ext) {
                extensions_to_enable.push(ext);
                debug!("Enabling optional device extension: {:?}", ext);
            } else {
                debug!("Optional device extension not available: {:?}", ext);
            }
        }

        for &ext in required_extensions {
            debug!("Enabling required device extension: {:?}", ext);
        }

        // EXTERNAL only covers producers on the same device and driver; clients may
        // render with anything, which only FOREIGN covers.
        let dmabuf_queue_family =
            if extensions_to_enable.contains(&ash::ext::queue_family_foreign::NAME) {
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            };

        let extension_ptrs: Vec<*const i8> = extensions_to_enable
            .iter()
            .map(|ext| ext.as_ptr())
            .collect();

        // Enable required features
        // Vulkan 1.2 features via the pNext chain
        let mut vulkan_12_features = vk::PhysicalDeviceVulkan12Features::default()
            // Timeline semaphores for better synchronization
            .timeline_semaphore(true);

        let device_features = vk::PhysicalDeviceFeatures::default();

        let mut features2 = vk::PhysicalDeviceFeatures2::default()
            .features(device_features)
            .push_next(&mut vulkan_12_features);

        // Create the logical device
        let device_create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_create_infos)
            .enabled_extension_names(&extension_ptrs)
            .push_next(&mut features2);

        let device =
            unsafe { instance.create_device(physical_device.handle(), &device_create_info, None) }
                .context("Failed to create logical device")?;

        info!("Vulkan logical device created");

        let external_memory_fd = ash::khr::external_memory_fd::Device::new(instance, &device);
        let image_drm_format_modifier =
            ash::ext::image_drm_format_modifier::Device::new(instance, &device);

        // Get the graphics queue
        let graphics_queue = unsafe { device.get_device_queue(graphics_queue_family, 0) };
        debug!("Got graphics queue from family {}", graphics_queue_family);

        Ok(Self {
            handle: DeviceRef::new(device, instance.clone()),
            external_memory_fd,
            image_drm_format_modifier,
            graphics_queue,
            graphics_queue_family,
            dmabuf_queue_family,
        })
    }

    /// Returns the raw Vulkan device handle.
    pub fn handle(&self) -> &ash::Device {
        &self.handle
    }

    /// Shared ownership of the logical device for objects created from it.
    pub fn retain(&self) -> DeviceRef {
        self.handle.clone()
    }

    /// The shared device handle, for identity checks.
    pub fn device_ref(&self) -> &DeviceRef {
        &self.handle
    }

    /// Returns the external memory FD device extension loader.
    pub fn external_memory_fd(&self) -> &ash::khr::external_memory_fd::Device {
        &self.external_memory_fd
    }

    /// Returns the DRM format modifier device extension loader.
    pub fn image_drm_format_modifier(&self) -> &ash::ext::image_drm_format_modifier::Device {
        &self.image_drm_format_modifier
    }

    /// Returns the graphics queue.
    pub fn graphics_queue(&self) -> vk::Queue {
        self.graphics_queue
    }

    /// Returns the graphics queue family index.
    pub fn graphics_queue_family(&self) -> u32 {
        self.graphics_queue_family
    }

    /// Queue family for ownership transfers of client DMA-BUFs:
    /// `QUEUE_FAMILY_FOREIGN_EXT` when supported, else `QUEUE_FAMILY_EXTERNAL`.
    pub fn dmabuf_queue_family(&self) -> u32 {
        self.dmabuf_queue_family
    }

    /// Waits for the device to become idle.
    ///
    /// This is useful for cleanup and synchronization.
    /// Preserves `vk::Result` in the error chain so callers can classify device loss.
    pub fn wait_idle(&self) -> anyhow::Result<()> {
        unsafe { self.handle.device_wait_idle() }
            .map_err(|err| anyhow::Error::new(err).context("Failed to wait for device idle"))
    }

    /// Submits command buffers to the graphics queue.
    ///
    /// This submits the given command buffers with synchronization:
    /// - Waits for `wait_semaphores` before execution
    /// - Signals `signal_semaphores` after execution
    /// - Signals `fence` when all commands complete
    pub fn submit_graphics(
        &self,
        command_buffers: &[vk::CommandBuffer],
        wait_semaphores: &[vk::Semaphore],
        wait_stages: &[vk::PipelineStageFlags],
        signal_semaphores: &[vk::Semaphore],
        fence: vk::Fence,
    ) -> anyhow::Result<()> {
        let submit_info = vk::SubmitInfo::default()
            .wait_semaphores(wait_semaphores)
            .wait_dst_stage_mask(wait_stages)
            .command_buffers(command_buffers)
            .signal_semaphores(signal_semaphores);

        unsafe {
            self.handle
                .queue_submit(self.graphics_queue, &[submit_info], fence)
        }
        .map_err(|err| anyhow::Error::new(err).context("Failed to submit to graphics queue"))
    }
}
