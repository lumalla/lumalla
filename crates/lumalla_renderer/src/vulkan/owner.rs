//! Shared ownership of the Vulkan instance and logical device.
//!
//! Every Vulkan object wrapper holds a [`DeviceRef`] instead of a raw `ash::Device`
//! copy, so the logical device (and the instance behind it) cannot be destroyed while
//! anything created from it is still alive — even if [`super::VulkanContext`] itself
//! has been dropped or replaced.

use std::ops::Deref;
use std::rc::Rc;

use ash::vk;
use log::info;

#[cfg(debug_assertions)]
pub(crate) struct DebugUtils {
    pub loader: ash::ext::debug_utils::Instance,
    pub messenger: vk::DebugUtilsMessengerEXT,
}

struct InstanceOwner {
    _entry: ash::Entry,
    instance: ash::Instance,
    #[cfg(debug_assertions)]
    debug_utils: Option<DebugUtils>,
}

impl Drop for InstanceOwner {
    fn drop(&mut self) {
        unsafe {
            #[cfg(debug_assertions)]
            if let Some(debug_utils) = self.debug_utils.take() {
                debug_utils
                    .loader
                    .destroy_debug_utils_messenger(debug_utils.messenger, None);
            }
            self.instance.destroy_instance(None);
        }
        info!("Vulkan instance destroyed");
    }
}

/// Shared handle to a Vulkan instance; destroyed with its last clone.
#[derive(Clone)]
pub struct InstanceRef(Rc<InstanceOwner>);

impl InstanceRef {
    pub(crate) fn new(
        entry: ash::Entry,
        instance: ash::Instance,
        #[cfg(debug_assertions)] debug_utils: Option<DebugUtils>,
    ) -> Self {
        Self(Rc::new(InstanceOwner {
            _entry: entry,
            instance,
            #[cfg(debug_assertions)]
            debug_utils,
        }))
    }
}

impl Deref for InstanceRef {
    type Target = ash::Instance;

    fn deref(&self) -> &ash::Instance {
        &self.0.instance
    }
}

struct DeviceOwner {
    device: ash::Device,
    /// The instance must outlive every device created from it.
    _instance: InstanceRef,
}

impl Drop for DeviceOwner {
    fn drop(&mut self) {
        info!("Destroying Vulkan logical device");
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
        }
    }
}

/// Shared handle to a Vulkan logical device; destroyed with its last clone.
#[derive(Clone)]
pub struct DeviceRef(Rc<DeviceOwner>);

impl DeviceRef {
    pub(crate) fn new(device: ash::Device, instance: InstanceRef) -> Self {
        Self(Rc::new(DeviceOwner {
            device,
            _instance: instance,
        }))
    }

    /// Whether both handles refer to the same logical device.
    pub fn same_device(&self, other: &DeviceRef) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Deref for DeviceRef {
    type Target = ash::Device;

    fn deref(&self) -> &ash::Device {
        &self.0.device
    }
}
