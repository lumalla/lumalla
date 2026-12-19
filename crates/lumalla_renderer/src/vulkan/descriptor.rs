//! Descriptor set layout and management

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::Context;
use ash::vk;
use log::{debug, warn};

use super::{Device, DeviceRef};

/// Represents a descriptor set layout.
///
/// Descriptor set layouts define the structure of descriptor sets,
/// which are used to bind resources (textures, buffers, etc.) to shaders.
pub struct DescriptorSetLayout {
    /// The Vulkan descriptor set layout handle
    handle: vk::DescriptorSetLayout,
    /// The device that owns this layout
    device: DeviceRef,
}

impl DescriptorSetLayout {
    pub fn new(
        device: &Device,
        bindings: &[vk::DescriptorSetLayoutBinding],
    ) -> anyhow::Result<Self> {
        let create_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(bindings);

        let handle = unsafe {
            device
                .handle()
                .create_descriptor_set_layout(&create_info, None)
        }
        .context("Failed to create descriptor set layout")?;

        debug!(
            "Created descriptor set layout with {} bindings",
            bindings.len()
        );

        Ok(Self {
            handle,
            device: device.retain(),
        })
    }

    /// Creates a descriptor set layout for a sampled image + separate sampler.
    pub fn new_texture_sampler(device: &Device) -> anyhow::Result<Self> {
        let image_binding = vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT);
        let sampler_binding = vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT);

        Self::new(device, &[image_binding, sampler_binding])
    }

    /// Returns the descriptor set layout handle.
    pub fn handle(&self) -> vk::DescriptorSetLayout {
        self.handle
    }
}

impl Drop for DescriptorSetLayout {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_descriptor_set_layout(self.handle, None);
        }
        debug!("Destroyed descriptor set layout");
    }
}

/// Pool for allocating descriptor sets.
pub struct DescriptorPool {
    handle: vk::DescriptorPool,
    device: DeviceRef,
}

impl DescriptorPool {
    pub fn new_combined_image_sampler(device: &Device, max_sets: u32) -> anyhow::Result<Self> {
        let image_pool = vk::DescriptorPoolSize {
            ty: vk::DescriptorType::SAMPLED_IMAGE,
            descriptor_count: max_sets,
        };
        let sampler_pool = vk::DescriptorPoolSize {
            ty: vk::DescriptorType::SAMPLER,
            descriptor_count: max_sets,
        };
        let pool_sizes = [image_pool, sampler_pool];
        let create_info = vk::DescriptorPoolCreateInfo::default()
            .pool_sizes(&pool_sizes)
            .max_sets(max_sets)
            .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET);

        let handle = unsafe { device.handle().create_descriptor_pool(&create_info, None) }
            .context("Failed to create descriptor pool")?;

        Ok(Self {
            handle,
            device: device.retain(),
        })
    }

    fn allocate_set(
        self: &Rc<Self>,
        layout: &Rc<DescriptorSetLayout>,
    ) -> Result<DescriptorSet, vk::Result> {
        let layouts = [layout.handle()];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.handle)
            .set_layouts(&layouts);

        let sets = unsafe { self.device.allocate_descriptor_sets(&allocate_info) }?;
        Ok(DescriptorSet {
            handle: sets[0],
            pool: Rc::clone(self),
            _layout: Rc::clone(layout),
        })
    }

    pub fn handle(&self) -> vk::DescriptorPool {
        self.handle
    }
}

/// Allocates sampler descriptor sets, adding a pool whenever the existing ones are full.
pub struct DescriptorAllocator {
    pools: RefCell<Vec<Rc<DescriptorPool>>>,
    sets_per_pool: u32,
}

impl DescriptorAllocator {
    pub fn new(sets_per_pool: u32) -> Self {
        Self {
            pools: RefCell::new(Vec::new()),
            sets_per_pool,
        }
    }

    pub fn allocate_sampler_set(
        &self,
        device: &Device,
        layout: &Rc<DescriptorSetLayout>,
    ) -> anyhow::Result<DescriptorSet> {
        let mut pools = self.pools.borrow_mut();
        // A pool referenced only from here has no live sets. Keep one such pool so
        // allocation at the boundary does not create and destroy pools repeatedly.
        let mut kept_empty = false;
        pools.retain(|pool| {
            if Rc::strong_count(pool) > 1 {
                true
            } else {
                !std::mem::replace(&mut kept_empty, true)
            }
        });

        for pool in pools.iter().rev() {
            match pool.allocate_set(layout) {
                Ok(set) => return Ok(set),
                Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {}
                Err(error) => return Err(error).context("Failed to allocate descriptor set"),
            }
        }

        let pool = Rc::new(DescriptorPool::new_combined_image_sampler(
            device,
            self.sets_per_pool,
        )?);
        debug!(
            "Added descriptor pool #{} ({} sets each)",
            pools.len() + 1,
            self.sets_per_pool
        );
        let set = pool
            .allocate_set(layout)
            .context("Failed to allocate descriptor set from a new pool")?;
        pools.push(pool);
        Ok(set)
    }
}

impl Drop for DescriptorPool {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_descriptor_pool(self.handle, None);
        }
        debug!("Destroyed descriptor pool");
    }
}

/// A descriptor set returned to its pool on drop.
///
/// Holds shares of its pool and layout, so neither can be destroyed first.
/// Callers must not drop a set that in-flight GPU work still binds.
pub struct DescriptorSet {
    handle: vk::DescriptorSet,
    pool: Rc<DescriptorPool>,
    _layout: Rc<DescriptorSetLayout>,
}

impl DescriptorSet {
    pub fn handle(&self) -> vk::DescriptorSet {
        self.handle
    }
}

impl Drop for DescriptorSet {
    fn drop(&mut self) {
        if let Err(err) = unsafe {
            self.pool
                .device
                .free_descriptor_sets(self.pool.handle, &[self.handle])
        } {
            warn!("Failed to free descriptor set: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vulkan::VulkanContext;

    #[test]
    #[ignore = "requires a Vulkan GPU"]
    fn hardware_allocator_adds_pools_and_drops_empty_ones() {
        let vulkan = VulkanContext::new(None).unwrap();
        let device = vulkan.device();
        let layout = Rc::new(DescriptorSetLayout::new_texture_sampler(device).unwrap());
        let allocator = DescriptorAllocator::new(2);

        let sets: Vec<_> = (0..5)
            .map(|_| allocator.allocate_sampler_set(device, &layout).unwrap())
            .collect();
        assert_eq!(allocator.pools.borrow().len(), 3);

        drop(sets);
        let _set = allocator.allocate_sampler_set(device, &layout).unwrap();
        assert_eq!(allocator.pools.borrow().len(), 1);
    }
}
