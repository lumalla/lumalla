//! GPU memory allocation using gpu-allocator

use anyhow::Context;
use ash::vk;
use gpu_allocator::vulkan::{Allocation, Allocator, AllocatorCreateDesc};
use gpu_allocator::{AllocationSizes, AllocatorDebugSettings};
use log::{info, warn};

use super::{Device, DeviceRef};

/// Wrapper around gpu-allocator for Vulkan memory management.
///
/// This provides efficient sub-allocation of GPU memory for images and buffers.
pub struct MemoryAllocator {
    allocator: Allocator,
    /// Declared after `allocator`: its drop frees memory blocks through this device.
    _device: DeviceRef,
}

impl MemoryAllocator {
    /// Creates a new memory allocator for the given device.
    pub fn new(
        instance: &ash::Instance,
        device: &Device,
        physical_device: vk::PhysicalDevice,
    ) -> anyhow::Result<Self> {
        let allocator = Allocator::new(&AllocatorCreateDesc {
            instance: instance.clone(),
            device: device.handle().clone(),
            physical_device,
            buffer_device_address: false, // We don't need this for basic compositing
            allocation_sizes: AllocationSizes::default(),
            debug_settings: AllocatorDebugSettings::default(),
        })
        .context("Failed to create GPU memory allocator")?;

        info!("GPU memory allocator created");

        Ok(Self {
            allocator,
            _device: device.retain(),
        })
    }

    /// Returns a reference to the underlying allocator.
    pub fn inner(&self) -> &Allocator {
        &self.allocator
    }

    /// Returns a mutable reference to the underlying allocator.
    pub fn inner_mut(&mut self) -> &mut Allocator {
        &mut self.allocator
    }

    /// Return a suballocation to the pool. Must be called instead of dropping [`Allocation`].
    pub fn free(&mut self, allocation: Allocation) {
        if let Err(err) = self.allocator.free(allocation) {
            warn!("Failed to free GPU allocation: {err}");
        }
    }
}

impl Drop for MemoryAllocator {
    fn drop(&mut self) {
        info!("Destroying GPU memory allocator");
        // Remaining DeviceMemory blocks are freed by gpu-allocator; call
        // [`Self::free`] on every live [`Allocation`] first to avoid leak reports.
    }
}
