//! Read-only Linux DRM inventory. Discover identity and node metadata without
//! opening `/dev/dri`, querying Vulkan, issuing power-state commands or probing drivers.
//! Missing metrics are `None`, never guessed from a vendor, name, or PCI class.
//! Render-node presence is an *advertised candidate*, not a promise that Vulkan
//! or a particular capture/presentation backend is supported.
//!
//! Sources: kernel DRM sysfs device links (`sys/class/drm`), PCI vendor/device
//! IDs and driver symlinks, AMDGPU documented `mem_info_vram_*` and
//! `gpu_busy_percent`, hwmon `temp*_input`. Integrated/discrete is not reliably
//! provided by generic sysfs; the already-matched renderer may later annotate
//! it from its actual VkPhysicalDeviceType (informational, not compatibility).
use super::{valid_bdf, Reader};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const MAX_ENTRIES: usize = 4096;
const MAX_DEVICES: usize = 64;
const MAX_NODES: usize = 32;
const MAX_SENSORS: usize = 128;
const MAX_FIELD_BYTES: u64 = 512;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum DeviceId {
    /// Canonical lower-case PCI domain:bus:device.function.
    Pci(String),
    /// Canonical path relative to sysfs; not a PCI address. Suitable for
    /// matching a platform/virtual device in the current inventory, not as a
    /// permanent hardware identifier across boots.
    NonPci(PathBuf),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuKind {
    Integrated,
    Discrete,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum NodeKind {
    Card,
    Render,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DrmNode {
    pub kind: NodeKind,
    pub index: u32,
    /// Major and minor from sysfs; useful with VK_EXT_physical_device_drm.
    pub major_minor: Option<(u32, u32)>,
}
impl DrmNode {
    pub fn path(&self) -> PathBuf {
        let prefix = match self.kind {
            NodeKind::Card => "card",
            NodeKind::Render => "renderD",
        };
        PathBuf::from("/dev/dri").join(format!("{prefix}{}", self.index))
    }
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: DeviceId,
    pub vendor_id: Option<u16>,
    pub device_id: Option<u16>,
    pub driver: Option<String>,
    pub product_name: Option<String>,
    pub kind: GpuKind,
    pub nodes: Vec<DrmNode>,
    /// Driver-reported VRAM bytes. Some integrated GPUs expose a carved-out
    /// memory region; this value does not classify the hardware as discrete.
    pub vram_total: Option<u64>,
    relative_device_path: PathBuf,
}
impl Device {
    pub fn bdf(&self) -> Option<&str> {
        match &self.id {
            DeviceId::Pci(bdf) => Some(bdf),
            DeviceId::NonPci(_) => None,
        }
    }
    pub fn render_nodes(&self) -> impl Iterator<Item = &DrmNode> {
        self.nodes.iter().filter(|n| n.kind == NodeKind::Render)
    }
    pub fn card_nodes(&self) -> impl Iterator<Item = &DrmNode> {
        self.nodes.iter().filter(|n| n.kind == NodeKind::Card)
    }
    pub fn render_candidate(&self) -> bool {
        self.render_nodes().next().is_some()
    }
}

#[derive(Debug, Default)]
pub struct Inventory {
    pub devices: Vec<Device>,
    /// False when sysfs is missing/inaccessible, a candidate has a malformed
    /// or escaped link, or resource bounds were reached. Remains true for a
    /// legitimately empty DRM directory and missing optional attributes.
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    RequestedCpu,
    NoRenderNodes,
    Ambiguous,
    IncompleteInventory,
    MissingDevice,
    DisplayOnly,
}
#[derive(Debug, Clone, Copy)]
pub enum Select<'a> {
    Auto,
    Cpu,
    Device(&'a DeviceId),
}
#[derive(Debug)]
pub enum Selection<'a> {
    /// Metadata-only candidate, backend still has to verify capabilities.
    Candidate(&'a Device),
    Cpu(Fallback),
}

impl Inventory {
    /// Automatic selection chooses only a single unambiguous advertised render
    /// candidate from a complete inventory. Explicit selection never silently
    /// switches to another GPU. CPU fallback needs no DRM device or fd.
    pub fn select(&self, choice: Select<'_>) -> Selection<'_> {
        match choice {
            Select::Cpu => Selection::Cpu(Fallback::RequestedCpu),
            Select::Device(id) => match self.devices.iter().find(|d| &d.id == id) {
                Some(d) if d.render_candidate() => Selection::Candidate(d),
                Some(_) => Selection::Cpu(Fallback::DisplayOnly),
                None => Selection::Cpu(Fallback::MissingDevice),
            },
            Select::Auto if !self.complete => Selection::Cpu(Fallback::IncompleteInventory),
            Select::Auto => {
                let mut candidates = self.devices.iter().filter(|d| d.render_candidate());
                match (candidates.next(), candidates.next()) {
                    (Some(d), None) => Selection::Candidate(d),
                    (None, _) => Selection::Cpu(Fallback::NoRenderNodes),
                    _ => Selection::Cpu(Fallback::Ambiguous),
                }
            }
        }
    }

    /// Accept a kind from a renderer that has already matched its actual device
    /// identity (e.g. Vulkan physical-device PCI BDF/DRM major-minor). No probe
    /// occurs here. Never use a vendor or VRAM-size heuristic to populate it.
    pub fn annotate_backend_kind(&mut self, id: &DeviceId, kind: GpuKind) -> bool {
        let Some(device) = self.devices.iter_mut().find(|d| &d.id == id) else {
            return false;
        };
        device.kind = kind;
        true
    }
}

#[derive(Debug, Default)]
pub struct Metrics {
    pub gpu: super::Gpu,
    /// False if temperature enumeration failed or was truncated. Numeric
    /// attributes can independently be absent on any driver.
    pub sensors_complete: bool,
}

pub(super) fn rooted_sys(reader: &Reader) -> Option<PathBuf> {
    let root = fs::canonicalize(&reader.0).ok()?;
    let expected = root.join("sys");
    let sys = fs::canonicalize(&expected).ok()?;
    // Do not follow a replacement 'sys' symlink outside the supplied root,
    // nor accept one that points at an unrelated directory inside the root.
    (sys == expected && sys.is_dir()).then_some(sys)
}

pub(super) fn inside(sys: &Path, path: &Path) -> Option<PathBuf> {
    let p = fs::canonicalize(path).ok()?;
    p.starts_with(sys).then_some(p)
}

pub(super) fn read_bytes(sys: &Path, path: &Path, max: u64) -> Option<Vec<u8>> {
    let p = inside(sys, path)?;
    if !p.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    // Sysfs attributes often report one PAGE_SIZE in stat but return tiny data.
    // Bound actual reads; never open a device/FIFO or an external link.
    File::open(p)
        .ok()?
        .take(max.checked_add(1)?)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

pub(super) fn read_attribute(sys: &Path, path: &Path) -> Option<String> {
    let bytes = read_bytes(sys, path, MAX_FIELD_BYTES)?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_owned())
}

pub(super) fn list(sys: &Path, path: &Path, cap: usize) -> Option<(Vec<PathBuf>, bool)> {
    let p = inside(sys, path)?;
    let mut result = Vec::new();
    let mut complete = true;
    for (i, entry) in fs::read_dir(p).ok()?.enumerate() {
        if i >= cap {
            complete = false;
            break;
        }
        match entry {
            Ok(e) => result.push(e.path()),
            Err(_) => complete = false,
        }
    }
    result.sort_unstable();
    Some((result, complete))
}

pub(super) fn parse_node(name: &str) -> Option<(NodeKind, u32)> {
    let (kind, digits) = match name.strip_prefix("renderD") {
        Some(digits) => (NodeKind::Render, digits),
        None => (NodeKind::Card, name.strip_prefix("card")?),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index = digits.parse::<u32>().ok()?;
    (index.to_string() == digits).then_some((kind, index))
}
fn hex_id(s: &str) -> Option<u16> {
    let bytes = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    if bytes.len() != 4 || !bytes.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(bytes, 16).ok()
}
fn major_minor(s: &str) -> Option<(u32, u32)> {
    let (major, minor) = s.split_once(':')?;
    if major.is_empty()
        || minor.is_empty()
        || !major
            .bytes()
            .chain(minor.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((major.parse().ok()?, minor.parse().ok()?))
}

pub(super) fn dev_id(sys: &Path, canonical: &Path) -> Option<DeviceId> {
    // Actual sysfs devices are represented under `devices`; a fake fixture can
    // also use a direct PCI devices directory. Ignore unrelated class files.
    if !(canonical.starts_with(sys.join("devices"))
        || canonical.starts_with(sys.join("bus/pci/devices")))
    {
        return None;
    }
    // Merely being named like a BDF does not prove a platform device is PCI.
    if let Some(bdf) = canonical.file_name()?.to_str().filter(|s| valid_bdf(s)) {
        let lower = bdf.to_ascii_lowercase();
        if inside(sys, &sys.join("bus/pci/devices").join(&lower)).as_deref() == Some(canonical) {
            return Some(DeviceId::Pci(lower));
        }
    }
    Some(DeviceId::NonPci(
        canonical.strip_prefix(sys).ok()?.to_owned(),
    ))
}
fn optional_driver(sys: &Path, p: &Path) -> Option<String> {
    let path = inside(sys, &p.join("driver"))?;
    let name = path.file_name()?.to_str()?;
    (!name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}
fn make_device(sys: &Path, p: &Path) -> Option<Device> {
    let id = dev_id(sys, p)?;
    // PCI vendor/device file format only claimed when identity was verified.
    let pci = matches!(id, DeviceId::Pci(_));
    Some(Device {
        id,
        vendor_id: pci
            .then(|| {
                read_attribute(sys, &p.join("vendor"))
                    .as_deref()
                    .and_then(hex_id)
            })
            .flatten(),
        device_id: pci
            .then(|| {
                read_attribute(sys, &p.join("device"))
                    .as_deref()
                    .and_then(hex_id)
            })
            .flatten(),
        driver: optional_driver(sys, p),
        product_name: read_attribute(sys, &p.join("product_name")),
        kind: GpuKind::Unknown,
        nodes: Vec::new(),
        vram_total: read_attribute(sys, &p.join("mem_info_vram_total"))
            .and_then(|s| s.parse().ok()),
        relative_device_path: p.strip_prefix(sys).ok()?.to_owned(),
    })
}

impl Reader {
    /// Enumerate DRM identities once (or on a deliberate refresh), grouping
    /// card and render aliases of the same canonical device. Optional fields
    /// remain absent. Does not read busy/temperature attributes or open nodes.
    pub fn gpu_inventory(&self) -> Inventory {
        let Some(sys) = rooted_sys(self) else {
            return Inventory::default();
        };
        let Some((entries, mut complete)) = list(&sys, &sys.join("class/drm"), MAX_ENTRIES) else {
            return Inventory::default();
        };
        let mut rows: BTreeMap<DeviceId, Device> = BTreeMap::new();
        for entry in entries {
            let Some(name) = entry.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some((kind, index)) = parse_node(name) else {
                // Ignore connectors (card0-DP-1) and other normal class files.
                // A node-looking numeric name that cannot be represented is bad.
                if ["card", "renderD"].into_iter().any(|p| {
                    name.strip_prefix(p)
                        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                }) {
                    complete = false;
                }
                continue;
            };
            let Some(node_path) = inside(&sys, &entry).filter(|p| p.is_dir()) else {
                complete = false;
                continue;
            };
            let Some(dev) = inside(&sys, &node_path.join("device")).filter(|p| p.is_dir()) else {
                complete = false;
                continue;
            };
            let Some(id) = dev_id(&sys, &dev) else {
                complete = false;
                continue;
            };
            if !rows.contains_key(&id) {
                if rows.len() >= MAX_DEVICES {
                    complete = false;
                    continue;
                }
                let Some(row) = make_device(&sys, &dev) else {
                    complete = false;
                    continue;
                };
                rows.insert(id.clone(), row);
            }
            let row = rows.get_mut(&id).unwrap();
            if row.nodes.len() >= MAX_NODES {
                complete = false;
                continue;
            }
            if row.nodes.iter().any(|n| n.kind == kind && n.index == index) {
                continue;
            }
            let major_minor = read_attribute(&sys, &node_path.join("dev"))
                .as_deref()
                .and_then(major_minor);
            if major_minor.is_some() && row.nodes.iter().any(|n| n.major_minor == major_minor) {
                // Conflicting aliases of the same fd identity. Keep a single
                // representative, not two selectable nodes, and require an
                // explicit/backend-verified choice instead of guessing.
                complete = false;
                continue;
            }
            row.nodes.push(DrmNode {
                kind,
                index,
                major_minor,
            });
        }
        let devices = rows
            .into_values()
            .map(|mut row| {
                row.nodes.sort_unstable_by_key(|n| (n.kind, n.index));
                row
            })
            .collect();
        Inventory { devices, complete }
    }

    /// Read optional metrics for one selected inventory row. Verify canonical
    /// identity before sampling, without walking other GPUs or opening a DRM fd.
    /// Unknown values (including unsupported busy or temperature) stay absent.
    /// Some drivers may wake a suspended GPU while reading live sensor files;
    /// keep this an explicit sampling step rather than part of discovery.
    pub fn gpu_metrics_for(&self, device: &Device) -> Option<Metrics> {
        let sys = rooted_sys(self)?;
        let p = inside(&sys, &sys.join(&device.relative_device_path))?;
        if !p.is_dir()
            || dev_id(&sys, &p)? != device.id
            || p.strip_prefix(&sys).ok()? != device.relative_device_path
        {
            return None;
        }
        // Catch a changed PCI identity after hot unplug/replug rather than
        // attaching another device's metrics to a stale descriptor.
        if device.vendor_id.is_some()
            && read_attribute(&sys, &p.join("vendor"))
                .as_deref()
                .and_then(hex_id)
                != device.vendor_id
        {
            return None;
        }
        if device.device_id.is_some()
            && read_attribute(&sys, &p.join("device"))
                .as_deref()
                .and_then(hex_id)
                != device.device_id
        {
            return None;
        }
        let mut sensors_complete = true;
        let mut temperatures = Vec::new();
        let hwmon = p.join("hwmon");
        if fs::symlink_metadata(&hwmon).is_ok() {
            if let Some((dirs, complete)) = list(&sys, &hwmon, MAX_NODES) {
                sensors_complete &= complete;
                'outer: for dir in dirs {
                    let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
                        sensors_complete = false;
                        continue;
                    };
                    if !name
                        .strip_prefix("hwmon")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                    {
                        continue;
                    }
                    let Some((files, complete)) = list(&sys, &dir, MAX_ENTRIES) else {
                        sensors_complete = false;
                        continue;
                    };
                    sensors_complete &= complete;
                    for file in files {
                        let Some(sensor) = file
                            .file_name()
                            .and_then(|s| s.to_str())
                            .and_then(|s| s.strip_suffix("_input"))
                        else {
                            continue;
                        };
                        if !sensor
                            .strip_prefix("temp")
                            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        {
                            continue;
                        }
                        if temperatures.len() >= MAX_SENSORS {
                            sensors_complete = false;
                            break 'outer;
                        }
                        temperatures.push(super::Temperature {
                            sensor: format!("{name}/{sensor}"),
                            label: read_attribute(&sys, &dir.join(format!("{sensor}_label"))),
                            millidegrees_c: read_attribute(&sys, &file)
                                .and_then(|s| s.parse().ok()),
                        });
                    }
                }
            } else {
                sensors_complete = false;
            }
        }
        temperatures.sort_by(|a, b| a.sensor.cmp(&b.sensor));
        Some(Metrics {
            sensors_complete,
            gpu: super::Gpu {
                busy_percent: read_attribute(&sys, &p.join("gpu_busy_percent"))
                    .and_then(|s| s.parse().ok())
                    .filter(|v| *v <= 100),
                vram_total: read_attribute(&sys, &p.join("mem_info_vram_total"))
                    .and_then(|s| s.parse().ok()),
                vram_used: read_attribute(&sys, &p.join("mem_info_vram_used"))
                    .and_then(|s| s.parse().ok()),
                temperatures: (!temperatures.is_empty()).then_some(temperatures),
            },
        })
    }
}

#[cfg(test)]
mod tests;
