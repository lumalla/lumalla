//! Vulkan instance creation and management

use std::ffi::{CStr, CString};

use anyhow::Context;
use ash::vk;
use log::{debug, info, warn};

#[cfg(debug_assertions)]
use super::owner::DebugUtils;
use super::{
    CommandPool, Device, Image, InstanceRef, MemoryAllocator, PhysicalDevice, RenderPass,
    StagingBuffer, StagingBufferPool,
};

/// Cap free-list length so in-flight frames cannot retain unbounded command buffers.
const MAX_FREE_COMMAND_BUFFERS: usize = 8;

/// Holds the core Vulkan objects needed for rendering.
///
/// This struct manages the Vulkan entry point (loader) and instance,
/// along with optional debug utilities for development.
pub struct VulkanContext {
    /// The Vulkan function loader
    entry: ash::Entry,
    /// The Vulkan instance (destroyed once this context and every device are gone)
    instance: InstanceRef,
    /// The selected physical device (GPU)
    physical_device: PhysicalDevice,
    /// The logical device (must be dropped before instance)
    device: Option<Device>,
    /// Command pool for graphics operations (must be destroyed before device)
    graphics_command_pool: Option<CommandPool>,
    /// Reusable primary command buffers (returned after GPU work completes).
    command_buffer_free: Vec<vk::CommandBuffer>,
    /// Memory allocator (must be destroyed before device)
    memory_allocator: Option<MemoryAllocator>,
    /// Reused host-visible staging buffers for SHM / label uploads (dropped before device).
    staging_pool: Option<StagingBufferPool>,
    /// Cached render pass for KMS scanout clears (dropped before device).
    scanout_render_pass: Option<RenderPass>,
    /// Cached render pass for incremental scanout compositing (dropped before device).
    scanout_render_pass_load: Option<RenderPass>,
}

impl VulkanContext {
    /// Creates a new Vulkan context with an instance configured for a Wayland compositor.
    ///
    /// This sets up:
    /// - Vulkan instance with appropriate extensions
    /// - Debug validation layers (in debug builds)
    ///
    /// When `preferred_drm_path` is set, device selection prefers the GPU that
    /// drives that primary node (needed so DMA-BUFs can be imported by the same KMS device).
    pub fn new(preferred_drm_path: Option<&std::path::Path>) -> anyhow::Result<Self> {
        // Load Vulkan dynamically
        let entry = unsafe { ash::Entry::load() }
            .context("Failed to load Vulkan. Is a Vulkan driver installed?")?;

        // Log Vulkan version info
        // SAFETY: The entry point was successfully loaded above
        match unsafe { entry.try_enumerate_instance_version() }? {
            Some(version) => {
                info!(
                    "Vulkan instance version: {}.{}.{}",
                    vk::api_version_major(version),
                    vk::api_version_minor(version),
                    vk::api_version_patch(version)
                );
            }
            None => {
                info!("Vulkan instance version: 1.0");
            }
        }

        // Query available extensions
        // SAFETY: The entry point was successfully loaded above
        let available_extensions = unsafe { entry.enumerate_instance_extension_properties(None) }?;
        let available_extension_names: Vec<&CStr> = available_extensions
            .iter()
            .map(|ext| ext.extension_name_as_c_str().unwrap_or(c""))
            .collect();

        debug!(
            "Available Vulkan instance extensions: {:?}",
            available_extension_names
        );

        // Determine which extensions to enable
        let mut extensions_to_enable: Vec<&CStr> = Vec::new();

        // Surface extensions for display output
        let desired_extensions: &[&CStr] = &[
            ash::khr::surface::NAME,
            ash::khr::display::NAME,
            #[cfg(debug_assertions)]
            ash::ext::debug_utils::NAME,
        ];

        for &ext in desired_extensions {
            if available_extension_names.contains(&ext) {
                extensions_to_enable.push(ext);
                debug!("Enabling Vulkan extension: {:?}", ext);
            } else {
                warn!("Vulkan extension not available: {:?}", ext);
            }
        }

        let extensions_ptrs: Vec<*const i8> = extensions_to_enable
            .iter()
            .map(|ext| ext.as_ptr())
            .collect();

        // Query available layers
        // SAFETY: The entry point was successfully loaded above
        let available_layers = unsafe { entry.enumerate_instance_layer_properties() }?;
        let available_layer_names: Vec<&CStr> = available_layers
            .iter()
            .map(|layer| layer.layer_name_as_c_str().unwrap_or(c""))
            .collect();

        debug!("Available Vulkan layers: {:?}", available_layer_names);

        // Enable validation layers in debug builds
        let mut layers_to_enable: Vec<&CStr> = Vec::new();

        #[cfg(debug_assertions)]
        {
            let validation_layer = c"VK_LAYER_KHRONOS_validation";
            if available_layer_names.contains(&validation_layer) {
                layers_to_enable.push(validation_layer);
                info!("Enabling Vulkan validation layers");
            } else {
                warn!("Vulkan validation layers not available");
            }
        }

        let layers_ptrs: Vec<*const i8> = layers_to_enable
            .iter()
            .map(|layer| layer.as_ptr())
            .collect();

        // Application info
        let app_name = CString::new("lumalla").unwrap();
        let engine_name = CString::new("lumalla").unwrap();

        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(&engine_name)
            .engine_version(vk::make_api_version(0, 0, 1, 0))
            .api_version(vk::API_VERSION_1_2);

        // Create instance
        let create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&extensions_ptrs)
            .enabled_layer_names(&layers_ptrs);

        let instance = unsafe { entry.create_instance(&create_info, None) }
            .context("Failed to create Vulkan instance")?;

        info!("Vulkan instance created successfully");

        // Set up debug messenger in debug builds
        #[cfg(debug_assertions)]
        let debug_utils = Self::setup_debug_messenger(&entry, &instance);
        let instance = InstanceRef::new(
            entry.clone(),
            instance,
            #[cfg(debug_assertions)]
            debug_utils,
        );

        // Select a physical device (prefer the KMS card we will modeset on)
        let physical_device = PhysicalDevice::select(&instance, preferred_drm_path)?;

        // Create the logical device
        let device = Device::new(&instance, &physical_device)?;

        // Create command pool for graphics operations
        let graphics_command_pool = CommandPool::new_graphics(&device)?;

        // Create memory allocator
        let memory_allocator = MemoryAllocator::new(&instance, &device, physical_device.handle())?;

        Ok(Self {
            entry,
            instance,
            physical_device,
            device: Some(device),
            graphics_command_pool: Some(graphics_command_pool),
            command_buffer_free: Vec::new(),
            memory_allocator: Some(memory_allocator),
            staging_pool: Some(StagingBufferPool::new()),
            scanout_render_pass: None,
            scanout_render_pass_load: None,
        })
    }

    /// Ensures the cached scanout render pass exists.
    pub fn ensure_scanout_render_pass(&mut self) -> anyhow::Result<()> {
        if self.scanout_render_pass.is_none() {
            self.scanout_render_pass = Some(RenderPass::new_for_scanout(
                self.device(),
                vk::Format::B8G8R8A8_UNORM,
            )?);
        }
        Ok(())
    }

    /// Ensures the cached incremental scanout render pass exists.
    pub fn ensure_scanout_render_pass_load(&mut self) -> anyhow::Result<()> {
        if self.scanout_render_pass_load.is_none() {
            self.scanout_render_pass_load = Some(RenderPass::new_for_scanout_load(
                self.device(),
                vk::Format::B8G8R8A8_UNORM,
            )?);
        }
        Ok(())
    }

    /// Returns the cached scanout render pass.
    pub fn scanout_render_pass(&self) -> anyhow::Result<&RenderPass> {
        self.scanout_render_pass
            .as_ref()
            .context("Scanout render pass not initialized")
    }

    /// Returns the cached incremental scanout render pass.
    pub fn scanout_render_pass_load(&self) -> anyhow::Result<&RenderPass> {
        self.scanout_render_pass_load
            .as_ref()
            .context("Incremental scanout render pass not initialized")
    }

    /// Sets up the Vulkan debug messenger for validation layer output.
    #[cfg(debug_assertions)]
    fn setup_debug_messenger(entry: &ash::Entry, instance: &ash::Instance) -> Option<DebugUtils> {
        let debug_utils_loader = ash::ext::debug_utils::Instance::new(entry, instance);

        let messenger_create_info = vk::DebugUtilsMessengerCreateInfoEXT::default()
            .message_severity(
                vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
                    | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING
                    | vk::DebugUtilsMessageSeverityFlagsEXT::INFO,
            )
            .message_type(
                vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                    | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                    | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
            )
            .pfn_user_callback(Some(vulkan_debug_callback));

        match unsafe {
            debug_utils_loader.create_debug_utils_messenger(&messenger_create_info, None)
        } {
            Ok(messenger) => {
                debug!("Vulkan debug messenger created");
                Some(DebugUtils {
                    loader: debug_utils_loader,
                    messenger,
                })
            }
            Err(e) => {
                warn!("Failed to create Vulkan debug messenger: {:?}", e);
                None
            }
        }
    }

    /// Returns a reference to the Vulkan instance.
    pub fn instance(&self) -> &ash::Instance {
        &self.instance
    }

    /// Returns a reference to the selected physical device.
    pub fn physical_device(&self) -> &PhysicalDevice {
        &self.physical_device
    }

    /// DRM format/modifier pairs this GPU can sample from as client DMA-BUFs.
    pub fn supported_dmabuf_formats(&self) -> Vec<(u32, u64)> {
        super::query_samplable_dmabuf_formats(self.instance(), self.physical_device().handle())
    }

    /// Returns a reference to the logical device.
    pub fn device(&self) -> &Device {
        self.device
            .as_ref()
            .expect("Device should always be present while VulkanContext is alive")
    }

    /// Creates a sampled BGRA texture for surface uploads.
    pub fn create_sampled_image(&mut self, width: u32, height: u32) -> anyhow::Result<Image> {
        let device = self
            .device
            .as_ref()
            .expect("Device should always be present while VulkanContext is alive");
        let allocator = self
            .memory_allocator
            .as_mut()
            .expect("Memory allocator should always be present while VulkanContext is alive");
        Image::new_2d(
            device,
            allocator,
            vk::Format::B8G8R8A8_UNORM,
            vk::Extent2D { width, height },
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
            vk::SampleCountFlags::TYPE_1,
        )
    }

    /// Returns a reference to the graphics command pool.
    pub fn graphics_command_pool(&self) -> &CommandPool {
        self.graphics_command_pool
            .as_ref()
            .expect("Command pool should always be present while VulkanContext is alive")
    }

    /// Returns a mutable reference to the memory allocator.
    pub fn memory_allocator_mut(&mut self) -> &mut MemoryAllocator {
        self.memory_allocator
            .as_mut()
            .expect("Memory allocator should always be present while VulkanContext is alive")
    }

    /// Borrow device and allocator together (disjoint fields).
    pub fn device_and_allocator_mut(&mut self) -> (&Device, &mut MemoryAllocator) {
        (
            self.device
                .as_ref()
                .expect("Device should always be present while VulkanContext is alive"),
            self.memory_allocator
                .as_mut()
                .expect("Memory allocator should always be present while VulkanContext is alive"),
        )
    }

    /// Acquire a reusable host-visible staging buffer with at least `size` bytes.
    pub fn acquire_staging(&mut self, size: vk::DeviceSize) -> anyhow::Result<StagingBuffer> {
        let device = self
            .device
            .as_ref()
            .expect("Device should always be present while VulkanContext is alive");
        let physical_device = &self.physical_device;
        self.staging_pool
            .as_mut()
            .expect("Staging pool should always be present while VulkanContext is alive")
            .acquire(device, physical_device, size)
    }

    /// Return staging buffers to the pool after GPU work that referenced them completed.
    ///
    /// Buffers from another device are dropped instead of pooled.
    pub fn release_staging_many(&mut self, buffers: impl IntoIterator<Item = StagingBuffer>) {
        let device = self.device().retain();
        self.staging_pool
            .as_mut()
            .expect("Staging pool should always be present while VulkanContext is alive")
            .release_many(
                buffers
                    .into_iter()
                    .filter(|buffer| buffer.device_ref().same_device(&device)),
            );
    }

    /// Free command buffers allocated from the graphics pool (not returned to the reuse list).
    pub fn free_command_buffers(&self, buffers: &[vk::CommandBuffer]) {
        if buffers.is_empty() {
            return;
        }
        self.graphics_command_pool()
            .free_command_buffers(self.device(), buffers);
    }

    /// Acquire a reusable primary command buffer (reset if recycled).
    pub fn acquire_command_buffer(&mut self) -> anyhow::Result<vk::CommandBuffer> {
        let device = self
            .device
            .as_ref()
            .expect("Device should always be present while VulkanContext is alive");
        if let Some(command_buffer) = self.command_buffer_free.pop() {
            unsafe {
                device
                    .handle()
                    .reset_command_buffer(command_buffer, vk::CommandBufferResetFlags::empty())
            }
            .context("Failed to reset recycled command buffer")?;
            return Ok(command_buffer);
        }
        self.graphics_command_pool()
            .allocate_command_buffer(device)
            .context("Failed to allocate command buffer")
    }

    /// Return command buffers to the reuse list after GPU work that referenced them completed.
    pub fn release_command_buffers(
        &mut self,
        buffers: impl IntoIterator<Item = vk::CommandBuffer>,
    ) {
        let mut overflow = Vec::new();
        for command_buffer in buffers {
            if self.command_buffer_free.len() < MAX_FREE_COMMAND_BUFFERS {
                self.command_buffer_free.push(command_buffer);
            } else {
                overflow.push(command_buffer);
            }
        }
        if !overflow.is_empty() {
            self.free_command_buffers(&overflow);
        }
    }

    /// Returns a reference to the Vulkan entry (function loader).
    pub fn entry(&self) -> &ash::Entry {
        &self.entry
    }

    /// Returns the DRM device path for the selected GPU, if available.
    ///
    /// This path corresponds to the primary DRM device (e.g., /dev/dri/card0)
    /// that should be used for modesetting operations.
    pub fn drm_device_path(&self) -> Option<&std::path::PathBuf> {
        self.physical_device.drm_device_path()
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        // Objects created from this device may outlive the context, but command
        // buffers die with the pool below, so no submitted work may still be running.
        if let Some(device) = self.device.as_ref() {
            let _ = device.wait_idle();
        }

        drop(self.scanout_render_pass_load.take());
        drop(self.scanout_render_pass.take());

        // Return pooled command buffers to the Vulkan pool before destroying it.
        if !self.command_buffer_free.is_empty() {
            let free = std::mem::take(&mut self.command_buffer_free);
            self.free_command_buffers(&free);
        }

        // Command pool must be destroyed before device
        if let (Some(command_pool), Some(device)) = (&mut self.graphics_command_pool, &self.device)
        {
            command_pool.destroy(device);
        }
        self.graphics_command_pool = None;

        // Staging buffers own device memory; clear before destroying the device.
        if let Some(pool) = self.staging_pool.as_mut() {
            pool.clear();
        }
        self.staging_pool = None;

        drop(self.memory_allocator.take());

        // Releases this context's share of the device; the device and instance are
        // destroyed once no object created from them remains.
        drop(self.device.take());
    }
}

/// Debug callback for Vulkan validation layers.
#[cfg(debug_assertions)]
unsafe extern "system" fn vulkan_debug_callback(
    message_severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    message_type: vk::DebugUtilsMessageTypeFlagsEXT,
    p_callback_data: *const vk::DebugUtilsMessengerCallbackDataEXT,
    _user_data: *mut std::ffi::c_void,
) -> vk::Bool32 {
    let callback_data = unsafe { &*p_callback_data };

    let message = if callback_data.p_message.is_null() {
        std::borrow::Cow::Borrowed("(no message)")
    } else {
        unsafe { CStr::from_ptr(callback_data.p_message) }.to_string_lossy()
    };

    let type_str = match message_type {
        vk::DebugUtilsMessageTypeFlagsEXT::GENERAL => "General",
        vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION => "Validation",
        vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE => "Performance",
        _ => "Unknown",
    };

    match message_severity {
        vk::DebugUtilsMessageSeverityFlagsEXT::ERROR => {
            log::error!("[Vulkan {}] {}", type_str, message);
        }
        vk::DebugUtilsMessageSeverityFlagsEXT::WARNING => {
            log::warn!("[Vulkan {}] {}", type_str, message);
        }
        vk::DebugUtilsMessageSeverityFlagsEXT::INFO => {
            log::info!("[Vulkan {}] {}", type_str, message);
        }
        _ => {
            log::debug!("[Vulkan {}] {}", type_str, message);
        }
    }

    vk::FALSE
}
