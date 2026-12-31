//! Bounded DRM sysfs connector inventory. Device links, status, enabled and
//! modes are read-only metadata; kernel modes_show exposes **names** only,
//! not refresh rates or the current mode. An enabled connector need not be
//! visible to this compositor. No DRM fd, subprocess, window query or modeset.
//!
//! Sources: kernel drivers/gpu/drm/drm_sysfs.c and DRM KMS UAPI. CTA-861 HDR
//! Static Metadata Data Block (extended tag 0x06) from a checksummed EDID is
//! an advertised sink capability, not compositor HDR support or active HDR.
//! No EDID identity/name/serial fields are extracted or retained. Rotation,
//! active resolution and refresh require an explicit compositor observation
//! (e.g. wl_output.current geometry/transform or XRandR current CRTC). DPMS
//! readback is intentionally omitted: Linux DRM documents it can be incorrect.

use super::{
    devices::{self, DeviceId, NodeKind},
    Reader,
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_ENTRIES: usize = 4096;
const MAX_CONNECTORS: usize = 128;
const MAX_MODES: usize = 256;
const MAX_MODE_BYTES: u64 = 16 * 1024;
const MAX_EDID_BYTES: u64 = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ConnectorId {
    pub device: DeviceId,
    pub card_index: u32,
    /// Per-GPU connector name (e.g. DP-1). Not required to persist over reboot.
    pub name: String,
    /// DRM object ID when present; not a persistent identifier across hotplug.
    pub object_id: Option<u32>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Connection {
    Connected,
    Disconnected,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// A named display connector, not proof that the compositor uses it.
    Display,
    Virtual,
    Writeback,
    Unknown,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdvertisedMode {
    /// Kernel mode name. Two timings/refresh rates may have the same name;
    /// identical names are deduplicated and are not distinct physical timings.
    pub name: String,
    /// Parsed only for standard numeric "widthxheight" (including i suffix).
    pub resolution: Option<Resolution>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdrAdvertisement {
    pub traditional_sdr: bool,
    pub traditional_hdr: bool,
    pub pq: bool,
    pub hlg: bool,
    pub static_metadata_type1: bool,
}

#[derive(Clone, Debug)]
pub struct Connector {
    pub id: ConnectorId,
    pub role: Role,
    /// Literal kernel connection status; None = unrecognized or unreadable.
    pub connection: Option<Connection>,
    /// Kernel reports assigned encoder (`enabled`); not active mode or HDR.
    pub encoder_enabled: Option<bool>,
    /// `None` means unavailable. An empty `Some` is an actual empty mode list.
    pub modes: Option<Vec<AdvertisedMode>>,
    pub modes_complete: bool,
    /// Missing/malformed/no supported CTA HDR block means unknown, not SDR-only.
    pub advertised_hdr: Option<HdrAdvertisement>,
    /// Only filled using a compositor/provider observation matched to this ID.
    pub active: Option<ActiveOutput>,
}
impl Connector {
    pub fn advertised_resolutions(&self) -> impl Iterator<Item = Resolution> + '_ {
        // Bounded mode count; repeated names can have same resolution e.g. i/p.
        self.modes
            .iter()
            .flatten()
            .filter_map(|m| m.resolution)
            .collect::<BTreeSet<_>>()
            .into_iter()
    }
}
#[derive(Debug, Default)]
pub struct DisplayInventory {
    pub connectors: Vec<Connector>,
    /// False for unavailable/invalid links, duplicate object identities or
    /// bounded enumeration. Optional missing sensor attributes are independent.
    pub complete: bool,
}

/// These fields describe actual metadata from a caller-owned compositor/backend,
/// not the first advertised mode. No provider is instantiated by `Reader`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataSource {
    WaylandCurrent,
    XrandrCurrent,
    Compositor,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshSource {
    /// The compositor's configured active mode, not the measured panel rate.
    CurrentMode,
    /// Measured/reported presentation refresh from compositor feedback.
    Presentation,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refresh {
    /// Millihertz (e.g. 59_940 for 59.94 Hz). 0 must be represented by None.
    pub millihertz: u32,
    pub source: RefreshSource,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveHdr {
    /// Explicit compositor color-management/backend result, never copied from EDID.
    pub enabled: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOutput {
    pub id: ConnectorId,
    pub source: MetadataSource,
    /// Explicit compositor state, not inferred from sysfs encoder assignment.
    pub enabled: Option<bool>,
    /// Observed active pixel resolution, before any client viewport scaling.
    pub resolution: Option<Resolution>,
    pub refresh: Option<Refresh>,
    pub transform: Option<Transform>,
    pub hdr: Option<ActiveHdr>,
}
/// A future Wayland/XRandR integration supplies already matched output
/// observations from its own authorized session. Prefer cached metadata: this
/// interface itself does no protocol initialization, polling or external I/O.
pub trait ActiveOutputProvider {
    fn current(&self, id: &ConnectorId) -> Option<ActiveOutput>;
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProviderResult {
    pub updated: usize,
    pub absent: usize,
    pub rejected: usize,
}

impl DisplayInventory {
    /// Refresh active metadata using exact connector IDs supplied by the backend.
    /// If identity or value validation fails, clear previous metadata rather
    /// than silently keeping stale or attributing a different monitor's mode.
    pub fn apply_provider(&mut self, provider: &impl ActiveOutputProvider) -> ProviderResult {
        let mut result = ProviderResult::default();
        for c in &mut self.connectors {
            c.active = None;
            if c.role == Role::Writeback || c.connection == Some(Connection::Disconnected) {
                continue;
            }
            match provider.current(&c.id) {
                None => result.absent += 1,
                Some(value) if value.id == c.id && valid_active(&value) => {
                    c.active = Some(value);
                    result.updated += 1;
                }
                Some(_) => result.rejected += 1,
            }
        }
        result
    }
}
fn valid_resolution(r: Resolution) -> bool {
    (1..=65535).contains(&r.width) && (1..=65535).contains(&r.height)
}
fn valid_active(v: &ActiveOutput) -> bool {
    if v.enabled == Some(false)
        && (v.resolution.is_some() || v.refresh.is_some() || v.hdr.is_some_and(|h| h.enabled))
    {
        return false;
    }
    v.resolution.is_none_or(valid_resolution)
        && v.refresh
            .is_none_or(|r| (1..=2_000_000).contains(&r.millihertz))
}
fn parse_mode_size(s: &str) -> Option<Resolution> {
    let text = s.strip_suffix('i').unwrap_or(s);
    let (w, h) = text.split_once('x')?;
    if w.is_empty() || h.is_empty() || !w.bytes().chain(h.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let size = Resolution {
        width: w.parse().ok()?,
        height: h.parse().ok()?,
    };
    valid_resolution(size).then_some(size)
}
fn mode_list(bytes: &[u8]) -> Option<(Vec<AdvertisedMode>, bool)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut unique = BTreeSet::new();
    let mut modes = Vec::new();
    let mut complete = true;
    for line in text.lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        if name.len() > 96 || name.chars().any(char::is_control) {
            complete = false;
            continue;
        }
        if unique.contains(name) {
            continue;
        }
        if modes.len() >= MAX_MODES {
            complete = false;
            break;
        }
        unique.insert(name);
        modes.push(AdvertisedMode {
            name: name.to_owned(),
            resolution: parse_mode_size(name),
        });
    }
    Some((modes, complete))
}
fn checksum(block: &[u8]) -> bool {
    block.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) == 0
}
fn parse_hdr(edid: &[u8]) -> Option<HdrAdvertisement> {
    if edid.len() < 128
        || !edid.len().is_multiple_of(128)
        || edid[..8] != [0, 255, 255, 255, 255, 255, 255, 0]
        || (usize::from(edid[126]) + 1) * 128 != edid.len()
        || !edid
            .as_chunks::<128>()
            .0
            .iter()
            .all(|block| checksum(block))
    {
        return None;
    }
    let mut result = None::<HdrAdvertisement>;
    for ext in edid[128..].as_chunks::<128>().0 {
        if ext[0] != 0x02 || ext[1] < 3 {
            continue;
        }
        let end = usize::from(ext[2]);
        if end == 0 {
            continue;
        }
        if !(4..=127).contains(&end) {
            return None;
        }
        let mut pos = 4;
        while pos < end {
            let tag = ext[pos] >> 5;
            let len = usize::from(ext[pos] & 0x1f);
            pos += 1;
            if len > end - pos {
                return None;
            }
            let data = &ext[pos..pos + len];
            pos += len;
            if tag != 7 || data.first() != Some(&0x06) {
                continue;
            }
            if data.len() < 3 {
                return None;
            }
            let r = result.get_or_insert_with(HdrAdvertisement::default);
            r.traditional_sdr |= data[1] & 1 != 0;
            r.traditional_hdr |= data[1] & 2 != 0;
            r.pq |= data[1] & 4 != 0;
            r.hlg |= data[1] & 8 != 0;
            r.static_metadata_type1 |= data[2] & 1 != 0;
        }
    }
    result
}
fn connector_name(s: &str) -> Option<(u32, &str)> {
    let (card, conn) = s.split_once('-')?;
    let (kind, index) = devices::parse_node(card)?;
    if kind != NodeKind::Card
        || conn.is_empty()
        || conn.len() > 96
        || !conn.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || conn.split('-').any(str::is_empty)
        || !conn
            .rsplit_once('-')
            .is_some_and(|(_, idx)| !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((index, conn))
}
fn role(name: &str) -> Role {
    if name.starts_with("Writeback-") {
        Role::Writeback
    } else if name.starts_with("Virtual-") {
        Role::Virtual
    } else if [
        "VGA-",
        "DVI-",
        "Composite-",
        "SVIDEO-",
        "LVDS-",
        "Component-",
        "DIN-",
        "DP-",
        "HDMI-",
        "TV-",
        "eDP-",
        "DSI-",
        "DPI-",
        "SPI-",
        "USB-",
    ]
    .into_iter()
    .any(|prefix| name.starts_with(prefix))
    {
        Role::Display
    } else {
        Role::Unknown
    }
}

impl Reader {
    /// Read bounded connector metadata. Does not read active modes from
    /// guesses, does not force EDID probing or alter any setting.
    pub fn display_inventory(&self) -> DisplayInventory {
        let Some(sys) = devices::rooted_sys(self) else {
            return DisplayInventory::default();
        };
        let Some((entries, mut complete)) =
            devices::list(&sys, &sys.join("class/drm"), MAX_ENTRIES)
        else {
            return DisplayInventory::default();
        };
        let mut connectors = Vec::new();
        let mut seen_paths = BTreeSet::new();
        let mut seen_objects = BTreeSet::new();
        let mut cards = BTreeMap::<u32, Option<(std::path::PathBuf, DeviceId)>>::new();
        for entry in entries {
            let Some(name) = entry.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some((card_index, name)) = connector_name(name) else {
                continue;
            };
            if connectors.len() >= MAX_CONNECTORS {
                complete = false;
                break;
            }
            let Some((card, device)) = cards
                .entry(card_index)
                .or_insert_with(|| {
                    let card = devices::inside(
                        &sys,
                        &sys.join("class/drm").join(format!("card{card_index}")),
                    )?;
                    let device = devices::inside(&sys, &card.join("device"))?;
                    Some((card, devices::dev_id(&sys, &device)?))
                })
                .as_ref()
            else {
                complete = false;
                continue;
            };
            let Some(path) = devices::inside(&sys, &entry).filter(|p| p.is_dir()) else {
                complete = false;
                continue;
            };
            // Kernel connector is parented by its DRM card; trust neither name
            // alone nor a class alias pointing at an unrelated device/card.
            if path.parent() != Some(card.as_path())
                || devices::inside(&sys, &path.join("device")).as_ref() != Some(card)
            {
                complete = false;
                continue;
            }
            if !seen_paths.insert(path.clone()) {
                complete = false;
                continue;
            }
            let read = |field: &str| devices::read_attribute(&sys, &path.join(field));
            let object_id = read("connector_id")
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|n| *n > 0);
            if object_id.is_some_and(|id| !seen_objects.insert((device.clone(), card_index, id))) {
                complete = false;
                continue;
            }
            let connection = match read("status").as_deref() {
                Some("connected") => Some(Connection::Connected),
                Some("disconnected") => Some(Connection::Disconnected),
                Some("unknown") => Some(Connection::Unknown),
                _ => None,
            };
            let encoder_enabled = match read("enabled").as_deref() {
                Some("enabled") => Some(true),
                Some("disabled") => Some(false),
                _ => None,
            };
            let (modes, modes_complete) =
                match devices::read_bytes(&sys, &path.join("modes"), MAX_MODE_BYTES)
                    .as_deref()
                    .and_then(mode_list)
                {
                    Some((modes, ok)) => (Some(modes), ok),
                    None => (None, false),
                };
            let role = role(name);
            let advertised_hdr =
                if connection == Some(Connection::Disconnected) || role == Role::Writeback {
                    None
                } else {
                    devices::read_bytes(&sys, &path.join("edid"), MAX_EDID_BYTES)
                        .as_deref()
                        .and_then(parse_hdr)
                };
            connectors.push(Connector {
                id: ConnectorId {
                    device: device.clone(),
                    card_index,
                    name: name.to_owned(),
                    object_id,
                },
                role,
                connection,
                encoder_enabled,
                modes,
                modes_complete,
                advertised_hdr,
                active: None,
            });
        }
        connectors.sort_by(|a, b| a.id.cmp(&b.id));
        DisplayInventory {
            connectors,
            complete,
        }
    }
}

#[cfg(test)]
mod tests;
