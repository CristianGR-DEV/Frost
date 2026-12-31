//! Discovery creates no logical device, frame buffer or queue submission.
use crate::capacity::{self, Grid, Layout, Limits, Rejection};
use ash::{vk, Instance};
use std::ffi::CStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceKey {
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

impl DeviceKey {
    fn validate(self) -> Result<Self, &'static str> {
        if self.device_uuid == [0; 16] || self.driver_uuid == [0; 16] {
            return Err("missing stable Vulkan identity");
        }
        Ok(self)
    }
}

impl std::fmt::Display for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.device_uuid {
            write!(f, "{byte:02x}")?;
        }
        write!(f, ":")?;
        for byte in self.driver_uuid {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for DeviceKey {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        fn uuid(s: &str) -> Result<[u8; 16], &'static str> {
            if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err("expected 32 hexadecimal digits per UUID");
            }
            let mut bytes = [0; 16];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| "invalid UUID")?;
            }
            Ok(bytes)
        }
        let (device, driver) = value.split_once(':').ok_or("expected deviceUUID:driverUUID")?;
        Self {
            device_uuid: uuid(device)?,
            driver_uuid: uuid(driver)?,
        }
        .validate()
    }
}

fn software(kind: vk::PhysicalDeviceType, name: &str) -> bool {
    kind == vk::PhysicalDeviceType::CPU || name.to_ascii_lowercase().contains("llvmpipe")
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
    pub(crate) nvidia_pci: Option<(u32, u32, u32, u32)>,
    pub load_path: Option<String>,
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
    describe: impl Fn(&T) -> DeviceKey,
) -> Result<usize, String> {
    if let Some(key) = requested {
        key.validate()?;
        let mut matches = items
            .iter()
            .enumerate()
            .filter(|(_, item)| describe(item) == key);
        let (index, _) = matches
            .next()
            .ok_or_else(|| format!("requested Vulkan device/driver unavailable: {key:?}"))?;
        if matches.next().is_some() {
            return Err(format!("ambiguous Vulkan identity: {key:?}"));
        }
        return Ok(index);
    }
    // Loader order after compatibility checks. Never rank by product name.
    (!items.is_empty())
        .then_some(0)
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
    if software(props.device_type, name) {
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
        }.validate()?,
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
        nvidia_pci: (props.vendor_id == 0x10de && has(ash::ext::pci_bus_info::NAME))
            .then_some((pci.pci_domain, pci.pci_bus, pci.pci_device, pci.pci_function)),
        load_path,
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
    fn loader_order_and_exact_identity() {
        let intel = key(1);
        let nvidia = DeviceKey { device_uuid: [3; 16], ..key(2) };
        let items = [intel, nvidia, key(2)];
        assert_eq!(select(&items, None, |x| *x), Ok(0));
        assert_eq!(select(&items, Some(nvidia), |x| *x), Ok(1));
        assert_eq!(select(&items, Some(key(2)), |x| *x), Ok(2));
        assert!(select(&items, Some(key(3)), |x| *x).is_err());
        assert!(select(&[intel; 2], Some(intel), |x| *x).is_err());
        assert!(select(&items[..0], None, |x| *x).is_err());
    }

    #[test]
    fn optical_key_format() {
        let value = format!("{}:{}", "01".repeat(16), "AB".repeat(16));
        assert_eq!(value.parse::<DeviceKey>(), Ok(key(0xab)));
        assert_eq!(key(0xab).to_string(), value.to_ascii_lowercase());
        for bad in ["", "0:1", &value[1..], &value.replace(':', "-"),
                    &value.replace("01", "00"), &value.replace("AB", "00"),
                    &value.replace("01", "é")] {
            assert!(bad.parse::<DeviceKey>().is_err());
        }
    }

    #[test]
    fn rejects_software_even_if_misclassified() {
        assert!(software(vk::PhysicalDeviceType::CPU, "software"));
        assert!(software(vk::PhysicalDeviceType::OTHER, "LLVMpipe (LLVM)"));
        assert!(!software(vk::PhysicalDeviceType::INTEGRATED_GPU, "Intel UHD"));
        assert!(!software(vk::PhysicalDeviceType::DISCRETE_GPU, "NVIDIA RTX 3050"));
    }
}
