//! Vulkan-allocated images exported as DMA-BUFs for KMS scanout.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use anyhow::Context;
use ash::vk;
use log::debug;

use super::{Device, DeviceRef, PhysicalDevice};

/// The DRM_FORMAT_MOD_LINEAR modifier value.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// The DRM_FORMAT_MOD_INVALID modifier value.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ffffffffffffff;

/// DRM fourcc: XRGB8888 ('XR24').
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

/// DRM fourcc: ARGB8888 ('AR24').
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

/// DRM fourcc: XBGR8888 ('XB24').
pub const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

/// DRM fourcc: ABGR8888 ('AB24').
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");

struct OwnedImage {
    handle: vk::Image,
    device: DeviceRef,
}

impl Drop for OwnedImage {
    fn drop(&mut self) {
        unsafe { self.device.destroy_image(self.handle, None) };
    }
}

struct OwnedMemory {
    handle: vk::DeviceMemory,
    device: DeviceRef,
}

impl Drop for OwnedMemory {
    fn drop(&mut self) {
        unsafe { self.device.free_memory(self.handle, None) };
    }
}

struct OwnedImageView {
    handle: vk::ImageView,
    device: DeviceRef,
}

impl Drop for OwnedImageView {
    fn drop(&mut self) {
        unsafe { self.device.destroy_image_view(self.handle, None) };
    }
}

/// A Vulkan image allocated for DMA-BUF export (and later KMS scanout).
pub struct DmaBufImage {
    // Drop order matters: the view must be destroyed before its image.
    view: OwnedImageView,
    image: OwnedImage,
    memory: OwnedMemory,
    format: vk::Format,
    extent: vk::Extent2D,
    modifier: u64,
    stride: u32,
    offset: u32,
    /// Byte size of plane 0 (from subresource layout); used for PipeWire maxsize.
    size: u32,
    device: DeviceRef,
    external_memory_fd: ash::khr::external_memory_fd::Device,
}

impl DmaBufImage {
    /// Allocates a LINEAR exportable image suitable for rendering and KMS scanout.
    pub fn allocate(
        device: &Device,
        physical_device: &PhysicalDevice,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> anyhow::Result<Self> {
        Self::allocate_with_modifiers(
            device,
            physical_device,
            width,
            height,
            format,
            &[DRM_FORMAT_MOD_LINEAR],
        )
    }

    /// Allocates an exportable image, preferring a tiled modifier when available.
    ///
    /// Tries single-plane non-LINEAR modifiers that support render+blit usage first,
    /// then falls back to [`DRM_FORMAT_MOD_LINEAR`]. Vulkan may pick any modifier
    /// from the candidate list, so LINEAR is only included in the fallback attempt.
    pub fn allocate_for_screencast(
        device: &Device,
        physical_device: &PhysicalDevice,
        instance: &ash::Instance,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> anyhow::Result<Self> {
        let modifiers = query_exportable_format_modifiers(
            instance,
            physical_device.handle(),
            format,
        );
        let tiled: Vec<u64> = modifiers
            .iter()
            .copied()
            .filter(|m| *m != DRM_FORMAT_MOD_LINEAR)
            .collect();
        if !tiled.is_empty() {
            match Self::allocate_with_modifiers(
                device,
                physical_device,
                width,
                height,
                format,
                &tiled,
            ) {
                Ok(image) => {
                    debug!(
                        "Screencast image using tiled modifier {:#x} ({} candidates)",
                        image.modifier(),
                        tiled.len()
                    );
                    return Ok(image);
                }
                Err(err) => {
                    debug!(
                        "Tiled screencast modifiers {:?} failed ({err:#}); falling back to LINEAR",
                        tiled
                    );
                }
            }
        }
        Self::allocate_with_modifiers(
            device,
            physical_device,
            width,
            height,
            format,
            &[DRM_FORMAT_MOD_LINEAR],
        )
    }

    /// Allocates an exportable image using one of the given DRM modifiers.
    ///
    /// The implementation may select any modifier from `modifiers`. Callers that
    /// need a specific class (e.g. tiled-only) should pass a filtered list.
    pub fn allocate_with_modifiers(
        device: &Device,
        physical_device: &PhysicalDevice,
        width: u32,
        height: u32,
        format: vk::Format,
        modifiers: &[u64],
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(width > 0 && height > 0, "Image dimensions must be non-zero");
        anyhow::ensure!(!modifiers.is_empty(), "At least one DRM modifier is required");

        let extent = vk::Extent2D { width, height };

        let mut external_memory_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut modifier_list_info =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);

        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external_memory_info)
            .push_next(&mut modifier_list_info);

        let image = OwnedImage {
            handle: unsafe { device.handle().create_image(&image_info, None) }
                .context("Failed to create exportable Vulkan image")?,
            device: device.retain(),
        };

        let mut dedicated_requirements = vk::MemoryDedicatedRequirements::default();
        let mut memory_requirements2 =
            vk::MemoryRequirements2::default().push_next(&mut dedicated_requirements);
        let image_requirements_info =
            vk::ImageMemoryRequirementsInfo2::default().image(image.handle);
        unsafe {
            device.handle().get_image_memory_requirements2(
                &image_requirements_info,
                &mut memory_requirements2,
            );
        }
        let mem_requirements = memory_requirements2.memory_requirements;

        let memory_type_index = find_memory_type_index(
            physical_device.memory_properties(),
            mem_requirements.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .context("No DEVICE_LOCAL memory type for exportable image")?;

        let mut export_alloc_info = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated_alloc_info =
            vk::MemoryDedicatedAllocateInfo::default().image(image.handle);

        let mut alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_requirements.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut export_alloc_info);

        if dedicated_requirements.requires_dedicated_allocation == vk::TRUE
            || dedicated_requirements.prefers_dedicated_allocation == vk::TRUE
        {
            alloc_info = alloc_info.push_next(&mut dedicated_alloc_info);
        }

        let memory = OwnedMemory {
            handle: unsafe { device.handle().allocate_memory(&alloc_info, None) }
                .context("Failed to allocate exportable Vulkan memory")?,
            device: device.retain(),
        };

        unsafe { device.handle().bind_image_memory(image.handle, memory.handle, 0) }
            .context("Failed to bind exportable image memory")?;

        let mut modifier_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        unsafe {
            device
                .image_drm_format_modifier()
                .get_image_drm_format_modifier_properties(image.handle, &mut modifier_props)
        }
        .context("Failed to query DRM format modifier for image")?;

        let layout = unsafe {
            device.handle().get_image_subresource_layout(
                image.handle,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };

        let view_info = vk::ImageViewCreateInfo::default()
            .image(image.handle)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .components(vk::ComponentMapping::default())
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });

        let view = OwnedImageView {
            handle: unsafe { device.handle().create_image_view(&view_info, None) }
                .context("Failed to create image view for exportable image")?,
            device: device.retain(),
        };

        let stride = layout.row_pitch as u32;
        let offset = layout.offset as u32;
        let size = if layout.size > 0 {
            layout.size as u32
        } else {
            stride.saturating_mul(height)
        };

        debug!(
            "Allocated exportable Vulkan image: {}x{} format={:?} modifier={:#x} stride={} size={}",
            width, height, format, modifier_props.drm_format_modifier, stride, size
        );

        Ok(Self {
            image,
            memory,
            view,
            format,
            extent,
            modifier: modifier_props.drm_format_modifier,
            stride,
            offset,
            size,
            device: device.retain(),
            external_memory_fd: device.external_memory_fd().clone(),
        })
    }

    /// Exports the image memory as a DMA-BUF file descriptor.
    pub fn export_dma_buf(&self) -> anyhow::Result<OwnedFd> {
        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(self.memory.handle)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

        let fd = unsafe { self.external_memory_fd.get_memory_fd(&get_fd_info) }
            .context("Failed to export DMA-BUF from Vulkan memory")?;

        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Imports a client DMA-BUF as a sampled Vulkan image.
    ///
    /// Supports linear and single-plane tiled modifiers advertised by the GPU.
    pub fn import_from_dma_buf(
        device: &Device,
        physical_device: &PhysicalDevice,
        fd: OwnedFd,
        width: u32,
        height: u32,
        format: vk::Format,
        modifier: u64,
        offset: u64,
        stride: u32,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(width > 0 && height > 0, "Image dimensions must be non-zero");
        anyhow::ensure!(stride > 0, "Stride must be non-zero");

        let extent = vk::Extent2D { width, height };
        let mut plane_layouts = [vk::SubresourceLayout {
            offset,
            size: 0,
            row_pitch: stride as u64,
            array_pitch: 0,
            depth_pitch: 0,
        }];
        let mut modifier_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&mut plane_layouts);
        let mut external_memory_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external_memory_info)
            .push_next(&mut modifier_explicit);

        let image = OwnedImage {
            handle: unsafe { device.handle().create_image(&image_info, None) }
                .context("Failed to create Vulkan image for DMA-BUF import")?,
            device: device.retain(),
        };

        let mut dedicated_requirements = vk::MemoryDedicatedRequirements::default();
        let mut memory_requirements2 =
            vk::MemoryRequirements2::default().push_next(&mut dedicated_requirements);
        let image_requirements_info =
            vk::ImageMemoryRequirementsInfo2::default().image(image.handle);
        unsafe {
            device.handle().get_image_memory_requirements2(
                &image_requirements_info,
                &mut memory_requirements2,
            );
        }
        let mem_requirements = memory_requirements2.memory_requirements;

        let memory_type_index = find_memory_type_index(
            physical_device.memory_properties(),
            mem_requirements.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
        .context("No memory type for imported DMA-BUF")?;

        let mut import_fd_info = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(fd.as_raw_fd());
        let mut dedicated_alloc_info =
            vk::MemoryDedicatedAllocateInfo::default().image(image.handle);
        let mut alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_requirements.size.max(1))
            .memory_type_index(memory_type_index)
            .push_next(&mut import_fd_info);

        if dedicated_requirements.requires_dedicated_allocation == vk::TRUE
            || dedicated_requirements.prefers_dedicated_allocation == vk::TRUE
        {
            alloc_info = alloc_info.push_next(&mut dedicated_alloc_info);
        }

        let memory = OwnedMemory {
            handle: unsafe { device.handle().allocate_memory(&alloc_info, None) }
                .context("Failed to import DMA-BUF into Vulkan memory")?,
            device: device.retain(),
        };
        // Ownership of the FD transferred to Vulkan on success.
        std::mem::forget(fd);

        unsafe { device.handle().bind_image_memory(image.handle, memory.handle, 0) }
            .context("Failed to bind imported DMA-BUF memory")?;

        let view_info = vk::ImageViewCreateInfo::default()
            .image(image.handle)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .components(vk::ComponentMapping::default())
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let view = OwnedImageView {
            handle: unsafe { device.handle().create_image_view(&view_info, None) }
                .context("Failed to create image view for imported DMA-BUF")?,
            device: device.retain(),
        };

        debug!(
            "Imported DMA-BUF as Vulkan image: {}x{} format={:?} modifier={:#x} stride={}",
            width, height, format, modifier, stride
        );

        Ok(Self {
            image,
            memory,
            view,
            format,
            extent,
            modifier,
            stride,
            offset: offset as u32,
            size: stride.saturating_mul(height),
            device: device.retain(),
            external_memory_fd: device.external_memory_fd().clone(),
        })
    }

    pub fn image(&self) -> vk::Image {
        self.image.handle
    }

    pub fn view(&self) -> vk::ImageView {
        self.view.handle
    }

    pub fn format(&self) -> vk::Format {
        self.format
    }

    pub fn extent(&self) -> vk::Extent2D {
        self.extent
    }

    pub fn modifier(&self) -> u64 {
        self.modifier
    }

    pub fn stride(&self) -> u32 {
        self.stride
    }

    pub fn offset(&self) -> u32 {
        self.offset
    }

    /// Byte size of memory plane 0 (for PipeWire / importer maxsize).
    pub fn size(&self) -> u32 {
        self.size
    }

    pub(crate) fn device_ref(&self) -> &DeviceRef {
        &self.device
    }

    /// DRM fourcc matching this Vulkan format, if known.
    pub fn drm_fourcc(&self) -> Option<u32> {
        vulkan_to_drm_fourcc(self.format)
    }
}

impl Drop for DmaBufImage {
    fn drop(&mut self) {
        debug!("Destroying Vulkan DMA-BUF image");
    }
}

/// Maps a DRM fourcc to a Vulkan format for linear DMA-BUF import.
pub fn drm_fourcc_to_vulkan(fourcc: u32) -> Option<vk::Format> {
    match fourcc {
        DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 => Some(vk::Format::B8G8R8A8_UNORM),
        DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888 => Some(vk::Format::R8G8B8A8_UNORM),
        _ => None,
    }
}

/// Maps a Vulkan format to a DRM fourcc.
pub fn vulkan_to_drm_fourcc(format: vk::Format) -> Option<u32> {
    match format {
        vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => Some(DRM_FORMAT_ARGB8888),
        vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => Some(DRM_FORMAT_ABGR8888),
        _ => None,
    }
}

/// Queries DRM format/modifier pairs the GPU can sample from as DMA-BUF images.
///
/// Returns `(drm_fourcc, modifier)` entries suitable for `zwp_linux_dmabuf_v1`.
pub fn query_samplable_dmabuf_formats(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Vec<(u32, u64)> {
    const CANDIDATES: &[(u32, vk::Format)] = &[
        (DRM_FORMAT_ARGB8888, vk::Format::B8G8R8A8_UNORM),
        (DRM_FORMAT_XRGB8888, vk::Format::B8G8R8A8_UNORM),
        (DRM_FORMAT_ABGR8888, vk::Format::R8G8B8A8_UNORM),
        (DRM_FORMAT_XBGR8888, vk::Format::R8G8B8A8_UNORM),
    ];

    let mut out = Vec::new();
    for &(fourcc, format) in CANDIDATES {
        for modifier in query_format_modifiers(
            instance,
            physical_device,
            format,
            vk::FormatFeatureFlags::SAMPLED_IMAGE,
        ) {
            out.push((fourcc, modifier));
        }
    }

    if out.is_empty() {
        // Safe fallback so clients can still allocate linear buffers.
        out.extend_from_slice(&[
            (DRM_FORMAT_XRGB8888, DRM_FORMAT_MOD_LINEAR),
            (DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR),
        ]);
    }
    out
}

/// Single-plane DRM modifiers that can back a screencast render target + blit source.
pub fn query_exportable_format_modifiers(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<u64> {
    let required = vk::FormatFeatureFlags::COLOR_ATTACHMENT
        | vk::FormatFeatureFlags::TRANSFER_SRC
        | vk::FormatFeatureFlags::TRANSFER_DST
        | vk::FormatFeatureFlags::SAMPLED_IMAGE;
    let mut modifiers = query_format_modifiers(instance, physical_device, format, required);
    if modifiers.is_empty() {
        modifiers.push(DRM_FORMAT_MOD_LINEAR);
    }
    modifiers
}

fn query_format_modifiers(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
    required: vk::FormatFeatureFlags,
) -> Vec<u64> {
    let mut modifier_list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props = vk::FormatProperties2::default().push_next(&mut modifier_list);
    unsafe {
        instance.get_physical_device_format_properties2(physical_device, format, &mut props);
    }
    let count = modifier_list.drm_format_modifier_count as usize;
    if count == 0 {
        return vec![DRM_FORMAT_MOD_LINEAR];
    }

    let mut modifiers = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    modifier_list.p_drm_format_modifier_properties = modifiers.as_mut_ptr();
    modifier_list.drm_format_modifier_count = count as u32;
    let mut props = vk::FormatProperties2::default().push_next(&mut modifier_list);
    unsafe {
        instance.get_physical_device_format_properties2(physical_device, format, &mut props);
    }

    modifiers
        .into_iter()
        .filter(|props| {
            props.drm_format_modifier_plane_count == 1
                && props.drm_format_modifier_tiling_features.contains(required)
        })
        .map(|props| props.drm_format_modifier)
        .collect()
}

fn find_memory_type_index(
    memory_properties: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required_properties: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..memory_properties.memory_type_count).find(|&index| {
        let suitable = type_bits & (1 << index) != 0;
        let flags = memory_properties.memory_types[index as usize].property_flags;
        suitable && flags.contains(required_properties)
    })
}
