//! Explicit Vulkan device discovery and conservative resource preflight.
use super::*;
use std::ffi::CStr;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryEstimate {
    pub input_rgb_bytes: usize,
    pub output_rgb_bytes: usize,
    pub intermediate_device_bytes: usize,
}
impl MemoryEstimate {
    pub fn total_bytes(self) -> usize {
        self.input_rgb_bytes
            .saturating_add(self.output_rgb_bytes)
            .saturating_add(self.intermediate_device_bytes)
    }
    pub fn host_rgb_bytes(self) -> usize {
        self.input_rgb_bytes.saturating_add(self.output_rgb_bytes)
    }
    pub fn largest_buffer_bytes(self) -> usize {
        self.input_rgb_bytes
            .max(self.output_rgb_bytes)
            .max(self.intermediate_device_bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Discrete,
    Integrated,
    Virtual,
    Cpu,
    Other,
}

/// Capability snapshot. Budgets are optional estimates provided by the
/// driver; they are not allocation guarantees and may fluctuate.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub index: usize,
    pub name: String,
    pub kind: DeviceKind,
    pub vendor_id: u32,
    pub device_id: u32,
    pub api_version: u32,
    pub compute_family: Option<u32>,
    pub storage_buffer_8bit: bool,
    pub max_storage_buffer_bytes: u64,
    pub host_coherent_heap_bytes: u64,
    pub device_local_heap_bytes: u64,
    /// Sum over unique heaps supporting host-visible/coherent OR device-local.
    /// No double count when an iGPU shares the same heap.
    pub usable_heap_bytes: u64,
    /// Sum of (heap_budget - heap_usage) on device-local heaps, if
    /// VK_EXT_memory_budget is available. Advisory only.
    pub estimated_device_local_available: Option<u64>,
}

impl DeviceInfo {
    /// Check necessary capabilities and *logical* bytes before allocation.
    /// Does not account for alignment, memory type bits, fragmentation,
    /// current concurrent workloads or driver reservations.
    pub fn supports_estimate(&self, estimate: MemoryEstimate) -> bool {
        self.api_version >= vk::API_VERSION_1_2
            && self.compute_family.is_some()
            && self.storage_buffer_8bit
            && estimate.largest_buffer_bytes() as u64 <= self.max_storage_buffer_bytes
            && estimate.host_rgb_bytes() as u64 <= self.host_coherent_heap_bytes
            && estimate.intermediate_device_bytes as u64 <= self.device_local_heap_bytes
            && estimate.total_bytes() as u64 <= self.usable_heap_bytes
    }

    /// Does device-local advisory budget cover the intermediate alone?
    /// Host buffers may also occupy local memory depending on memory topology.
    pub fn intermediate_within_reported_budget(&self, estimate: MemoryEstimate) -> Option<bool> {
        self.estimated_device_local_available
            .map(|available| estimate.intermediate_device_bytes as u64 <= available)
    }
}

/// Read-only Vulkan enumeration. Returns all devices (including unsupported
/// CPU devices); never selects another adapter on behalf of the caller.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>, Error> {
    let entry = Entry::linked();
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
    // SAFETY: local instance, valid chained create infos.
    unsafe {
        let instance = entry.create_instance(
            &vk::InstanceCreateInfo::default().application_info(&app),
            None,
        )?;
        let result = instance
            .enumerate_physical_devices()
            .map_err(Error::from)
            .map(|devices| {
                devices
                    .into_iter()
                    .enumerate()
                    .map(|(i, p)| describe(&instance, i, p))
                    .collect()
            });
        instance.destroy_instance(None);
        result
    }
}

pub(crate) fn describe(instance: &Instance, index: usize, p: vk::PhysicalDevice) -> DeviceInfo {
    // SAFETY: p belongs to the live instance and all out structures are valid.
    unsafe {
        let properties = instance.get_physical_device_properties(p);
        let mut storage = vk::PhysicalDevice8BitStorageFeatures::default();
        if properties.api_version >= vk::API_VERSION_1_2 {
            instance.get_physical_device_features2(
                p,
                &mut vk::PhysicalDeviceFeatures2::default().push_next(&mut storage),
            );
        }
        let memory = instance.get_physical_device_memory_properties(p);
        let mut host_mask = 0u32;
        let mut device_mask = 0u32;
        let host_flags =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        for ty in &memory.memory_types[..memory.memory_type_count as usize] {
            if ty.property_flags.contains(host_flags) {
                host_mask |= 1 << ty.heap_index;
            }
            if ty
                .property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            {
                device_mask |= 1 << ty.heap_index;
            }
        }
        let sum = |mask: u32| -> u64 {
            memory.memory_heaps[..memory.memory_heap_count as usize]
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .fold(0u64, |acc, (_, heap)| acc.saturating_add(heap.size))
        };
        let budget = if properties.api_version >= vk::API_VERSION_1_2
            && instance
                .enumerate_device_extension_properties(p)
                .ok()
                .is_some_and(|ext| {
                    ext.iter().any(|e| {
                        CStr::from_ptr(e.extension_name.as_ptr()) == ash::ext::memory_budget::NAME
                    })
                }) {
            let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
            instance.get_physical_device_memory_properties2(
                p,
                &mut vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget),
            );
            Some(
                (0..memory.memory_heap_count as usize)
                    .filter(|i| device_mask & (1 << i) != 0)
                    .map(|i| budget.heap_budget[i].saturating_sub(budget.heap_usage[i]))
                    .fold(0u64, u64::saturating_add),
            )
        } else {
            None
        };
        let compute_family = instance
            .get_physical_device_queue_family_properties(p)
            .iter()
            .position(|q| q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::COMPUTE))
            .map(|i| i as u32);
        let kind = match properties.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => DeviceKind::Discrete,
            vk::PhysicalDeviceType::INTEGRATED_GPU => DeviceKind::Integrated,
            vk::PhysicalDeviceType::VIRTUAL_GPU => DeviceKind::Virtual,
            vk::PhysicalDeviceType::CPU => DeviceKind::Cpu,
            _ => DeviceKind::Other,
        };
        DeviceInfo {
            index,
            name: CStr::from_ptr(properties.device_name.as_ptr())
                .to_string_lossy()
                .into_owned(),
            kind,
            vendor_id: properties.vendor_id,
            device_id: properties.device_id,
            api_version: properties.api_version,
            compute_family,
            storage_buffer_8bit: storage.storage_buffer8_bit_access != 0,
            max_storage_buffer_bytes: u64::from(properties.limits.max_storage_buffer_range),
            host_coherent_heap_bytes: sum(host_mask),
            device_local_heap_bytes: sum(device_mask),
            usable_heap_bytes: sum(host_mask | device_mask),
            estimated_device_local_available: budget,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preflight_counts_shared_heap_once_and_budget_is_advisory() {
        let mut device = DeviceInfo {
            index: 0,
            name: "simulated integrated".into(),
            kind: DeviceKind::Integrated,
            vendor_id: 0,
            device_id: 0,
            api_version: vk::API_VERSION_1_2,
            compute_family: Some(0),
            storage_buffer_8bit: true,
            max_storage_buffer_bytes: 128 * 1024 * 1024,
            host_coherent_heap_bytes: 100,
            device_local_heap_bytes: 100,
            usable_heap_bytes: 100,
            estimated_device_local_available: Some(10),
        };
        let full = MemoryEstimate {
            input_rgb_bytes: 40,
            output_rgb_bytes: 30,
            intermediate_device_bytes: 40,
        };
        let compact = MemoryEstimate {
            intermediate_device_bytes: 20,
            ..full
        };
        assert!(!device.supports_estimate(full));
        assert!(device.supports_estimate(compact));
        assert_eq!(
            device.intermediate_within_reported_budget(compact),
            Some(false)
        );
        device.storage_buffer_8bit = false;
        assert!(!device.supports_estimate(compact));
        device.estimated_device_local_available = None;
        assert_eq!(device.intermediate_within_reported_budget(compact), None);
    }
}
