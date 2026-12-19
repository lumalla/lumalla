//! GPU memory allocation using gpu-allocator

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::Context;
use ash::vk;
use gpu_allocator::vulkan::{Allocation, AllocationCreateDesc, Allocator, AllocatorCreateDesc};
use gpu_allocator::{AllocationSizes, AllocatorDebugSettings};
use log::{info, warn};

use super::{Device, DeviceRef};

struct AllocatorOwner {
    allocator: RefCell<Allocator>,
    /// Declared after `allocator`: its drop frees memory blocks through this device.
    _device: DeviceRef,
}

impl Drop for AllocatorOwner {
    fn drop(&mut self) {
        info!("Destroying GPU memory allocator");
    }
}

/// Shared handle to a gpu-allocator instance for Vulkan memory management.
///
/// This provides efficient sub-allocation of GPU memory for images and buffers.
/// Every resource holding a suballocation keeps a clone, so the allocator (and
/// the memory blocks backing those resources) outlives them.
#[derive(Clone)]
pub struct MemoryAllocator(Rc<AllocatorOwner>);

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

        Ok(Self(Rc::new(AllocatorOwner {
            allocator: RefCell::new(allocator),
            _device: device.retain(),
        })))
    }

    pub(crate) fn allocate(&self, desc: &AllocationCreateDesc<'_>) -> anyhow::Result<Allocation> {
        self.0
            .allocator
            .borrow_mut()
            .allocate(desc)
            .context("GPU suballocation failed")
    }

    /// Return a suballocation to the pool.
    pub(crate) fn free(&self, allocation: Allocation) {
        if let Err(err) = self.0.allocator.borrow_mut().free(allocation) {
            warn!("Failed to free GPU allocation: {err}");
        }
    }
}
