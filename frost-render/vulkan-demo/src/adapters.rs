//! Discovery creates no logical device, frame buffer or queue submission.
use crate::capacity::{self, Grid, Layout, Limits, Rejection};
use ash::{vk, Instance};
use std::ffi::CStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceKey {
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

#[derive(Clone, Debug)]
pub struct Adapter {
    pub key: DeviceKey,
    pub name: String,
    pub driver: String,
    /// Static upper bounds. The largest coherent heap may not support
    /// a particular buffer. Never interpret this value as free memory.
    pub limits: Limits,
    pub memory_budget_supported: bool,
    pub load_path: Option<String>,
    pub(crate) legacy: bool,
    pub(crate) family: u32,
    pub(crate) timestamp_bits: u32,
    pub(crate) period_ns: f64,
}

impl Adapter {
    /// Preflight only. Actual alignment, type mask and remaining heap budget
    /// become known separately at allocation time.
    pub fn capacity(
        &self,
        width: u32,
        height: u32,
        slots: u32,
        grid: Grid,
    ) -> Result<Layout, Rejection> {
        capacity::checked(width, height, slots, grid, self.limits)
    }
}

pub(crate) struct Candidate {
    pub physical: vk::PhysicalDevice,
    pub info: Adapter,
}

pub(crate) fn select<T>(
    items: &[T],
    requested: Option<DeviceKey>,
    describe: impl Fn(&T) -> (DeviceKey, bool),
) -> Result<usize, String> {
    if let Some(key) = requested {
        let mut matches = items
            .iter()
            .enumerate()
            .filter(|(_, item)| describe(item).0 == key);
        let (index, _) = matches
            .next()
            .ok_or_else(|| format!("requested Vulkan device/driver unavailable: {key:?}"))?;
        if matches.next().is_some() {
            return Err(format!("ambiguous Vulkan identity: {key:?}"));
        }
        return Ok(index);
    }
    // Preserve the established default on this machine. Otherwise respect
    // loader order among compatible devices. Explicit choices never fall back.
    items
        .iter()
        .position(|item| describe(item).1)
        .or_else(|| (!items.is_empty()).then_some(0))
        .ok_or_else(|| "no eligible Vulkan compute device".to_owned())
}

pub(crate) unsafe fn discover(
    instance: &Instance,
) -> Result<(Vec<Candidate>, Vec<String>), vk::Result> {
    let mut candidates = Vec::new();
    let mut rejected = Vec::new();
    for physical in instance.enumerate_physical_devices()? {
        let props = instance.get_physical_device_properties(physical);
        let name = CStr::from_ptr(props.device_name.as_ptr())
            .to_string_lossy()
            .into_owned();
        match inspect(instance, physical, &props, &name) {
            Ok(info) => candidates.push(Candidate { physical, info }),
            Err(reason) => rejected.push(format!("{name}: {reason}")),
        }
    }
    Ok((candidates, rejected))
}

unsafe fn inspect(
    instance: &Instance,
    physical: vk::PhysicalDevice,
    props: &vk::PhysicalDeviceProperties,
    name: &str,
) -> Result<Adapter, String> {
    if props.api_version < vk::API_VERSION_1_2 {
        return Err("Vulkan 1.2 required".into());
    }
    if props.device_type == vk::PhysicalDeviceType::CPU {
        return Err("software device".into());
    }
    let l = &props.limits;
    if l.max_compute_work_group_invocations < 64
        || l.max_compute_work_group_size[0] < 8
        || l.max_compute_work_group_size[1] < 8
        || l.max_compute_shared_memory_size < 13600
        || l.max_push_constants_size < 60
    {
        return Err("unsupported compute shader limits".into());
    }
    let families = instance.get_physical_device_queue_family_properties(physical);
    let family = families
        .iter()
        .position(|q| {
            q.queue_count > 0
                && q.queue_flags.contains(vk::QueueFlags::COMPUTE)
                && q.timestamp_valid_bits > 0
        })
        .ok_or("no timestamp-capable compute queue")?;
    let extensions = instance
        .enumerate_device_extension_properties(physical)
        .map_err(|e| e.to_string())?;
    let has = |ext: &CStr| {
        extensions
            .iter()
            .any(|e| CStr::from_ptr(e.extension_name.as_ptr()) == ext)
    };
    let mut id = vk::PhysicalDeviceVulkan11Properties::default();
    let mut driver = vk::PhysicalDeviceVulkan12Properties::default();
    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
    let mut maintenance = vk::PhysicalDeviceMaintenance4Properties::default();
    let mut details = vk::PhysicalDeviceProperties2::default()
        .push_next(&mut id)
        .push_next(&mut driver);
    if has(ash::ext::physical_device_drm::NAME) {
        details = details.push_next(&mut drm);
    }
    if has(ash::ext::pci_bus_info::NAME) {
        details = details.push_next(&mut pci);
    }
    let has_max_buffer = has(ash::khr::maintenance4::NAME);
    if has_max_buffer {
        details = details.push_next(&mut maintenance);
    }
    instance.get_physical_device_properties2(physical, &mut details);
    let mem = instance.get_physical_device_memory_properties(physical);
    let flags = vk::MemoryPropertyFlags::HOST_COHERENT | vk::MemoryPropertyFlags::HOST_VISIBLE;
    let heap = mem.memory_types[..mem.memory_type_count as usize]
        .iter()
        .filter(|t| t.property_flags.contains(flags))
        .map(|t| mem.memory_heaps[t.heap_index as usize].size)
        .max()
        .ok_or("no coherent host-visible heap")?;
    let mut paths = Vec::new();
    if drm.has_render != 0 {
        paths.push(format!(
            "/sys/dev/char/{}:{}/device/gpu_busy_percent",
            drm.render_major, drm.render_minor
        ));
    }
    if drm.has_primary != 0 {
        paths.push(format!(
            "/sys/dev/char/{}:{}/device/gpu_busy_percent",
            drm.primary_major, drm.primary_minor
        ));
    }
    if has(ash::ext::pci_bus_info::NAME) {
        paths.push(format!(
            "/sys/bus/pci/devices/{:04x}:{:02x}:{:02x}.{}/gpu_busy_percent",
            pci.pci_domain, pci.pci_bus, pci.pci_device, pci.pci_function
        ));
    }
    let load_path = paths
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file());
    let mut storage_range = u64::from(l.max_storage_buffer_range);
    if has_max_buffer {
        storage_range = storage_range.min(maintenance.max_buffer_size);
    }
    Ok(Adapter {
        key: DeviceKey {
            device_uuid: id.device_uuid,
            driver_uuid: id.driver_uuid,
        },
        name: name.to_owned(),
        driver: CStr::from_ptr(driver.driver_info.as_ptr())
            .to_string_lossy()
            .into_owned(),
        limits: Limits {
            storage_range,
            max_allocation: id.max_memory_allocation_size,
            max_dispatch: l.max_compute_work_group_count,
            coherent_heap_size: heap,
            coherent_budget_remaining: None,
        },
        memory_budget_supported: has(ash::ext::memory_budget::NAME),
        load_path,
        legacy: name.contains("RX 6700 XT") && driver.driver_id == vk::DriverId::MESA_RADV,
        family: family as u32,
        timestamp_bits: families[family].timestamp_valid_bits,
        period_ns: l.timestamp_period as f64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(x: u8) -> DeviceKey {
        DeviceKey {
            device_uuid: [1; 16],
            driver_uuid: [x; 16],
        }
    }
    #[test]
    fn exact_identity_beats_preference_and_order() {
        let items = [(key(1), false), (key(2), true)];
        assert_eq!(select(&items, None, |x| *x), Ok(1));
        assert_eq!(select(&items, Some(key(1)), |x| *x), Ok(0));
        assert!(select(&items, Some(key(3)), |x| *x).is_err());
        assert!(select(&[items[0]; 2], Some(key(1)), |x| *x).is_err());
        assert_eq!(select(&items[..1], None, |x| *x), Ok(0));
        assert!(select(&items[..0], None, |x| *x).is_err());
    }
}
