use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
static COUNTER: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "frost-display-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join("sys/class/drm")).unwrap();
        fs::create_dir_all(root.join("sys/bus/pci/devices")).unwrap();
        Self { root }
    }
    fn card(&self, bdf: &str, index: u32) -> PathBuf {
        let device = self.root.join("sys/devices/pci0000:00").join(bdf);
        let card = device.join("drm").join(format!("card{index}"));
        fs::create_dir_all(&card).unwrap();
        std::os::unix::fs::symlink(&device, self.root.join("sys/bus/pci/devices").join(bdf))
            .unwrap();
        std::os::unix::fs::symlink(&device, card.join("device")).unwrap();
        std::os::unix::fs::symlink(
            &card,
            self.root.join("sys/class/drm").join(format!("card{index}")),
        )
        .unwrap();
        card
    }
    fn connector(&self, card: &Path, name: &str, id: &str) -> PathBuf {
        let path = card.join(name);
        fs::create_dir_all(&path).unwrap();
        std::os::unix::fs::symlink(card, path.join("device")).unwrap();
        std::os::unix::fs::symlink(&path, self.root.join("sys/class/drm").join(name)).unwrap();
        fs::write(path.join("connector_id"), id).unwrap();
        path
    }
    fn inventory(&self) -> DisplayInventory {
        Reader(self.root.clone()).display_inventory()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn sum_fix(block: &mut [u8]) {
    block[127] = 0;
    block[127] = 0u8.wrapping_sub(block.iter().fold(0u8, |s, b| s.wrapping_add(*b)));
}
fn edid(flags: u8, metadata: u8) -> Vec<u8> {
    let mut edid = vec![0; 256];
    edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
    // Deliberately include identity bytes; parser never extracts them.
    edid[8..16].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    edid[126] = 1;
    sum_fix(&mut edid[..128]);
    let ext = &mut edid[128..];
    ext[0] = 2;
    ext[1] = 3;
    ext[2] = 8;
    ext[4] = 0xe3;
    ext[5] = 0x06;
    ext[6] = flags;
    ext[7] = metadata;
    sum_fix(ext);
    edid
}

#[test]
fn multi_monitor_modes_and_hdr_are_advertised_not_active() {
    let f = Fixture::new();
    let c = f.card("0000:07:00.0", 1);
    let c2 = f.card("0000:00:02.0", 2);
    let p = f.connector(&c, "card1-DP-2", "573");
    fs::write(p.join("status"), "connected\n").unwrap();
    fs::write(p.join("enabled"), "enabled\n").unwrap();
    fs::write(
        p.join("modes"),
        "2560x1440\n2560x1440\n1920x1080\n1920x1080i\ncustom\n",
    )
    .unwrap();
    fs::write(p.join("edid"), edid(0b1101, 1)).unwrap();
    let p = f.connector(&c, "card1-HDMI-A-1", "588");
    fs::write(p.join("status"), "disconnected\n").unwrap();
    fs::write(p.join("enabled"), "disabled").unwrap();
    fs::write(p.join("modes"), "").unwrap();
    // A disconnected sink's stale EDID is not advertised as current.
    fs::write(p.join("edid"), edid(4, 1)).unwrap();
    let p = f.connector(&c, "card1-Writeback-1", "597");
    fs::write(p.join("status"), "unknown").unwrap();
    let p = f.connector(&c2, "card2-eDP-1", "573"); // object IDs scoped by DRM card
    fs::write(p.join("status"), "connected").unwrap();
    fs::write(p.join("modes"), "1920x1200\n").unwrap();
    let inv = f.inventory();
    assert!(inv.complete);
    assert_eq!(inv.connectors.len(), 4);
    let dp = inv.connectors.iter().find(|c| c.id.name == "DP-2").unwrap();
    assert_eq!(dp.id.device, DeviceId::Pci("0000:07:00.0".into()));
    assert_eq!(dp.id.object_id, Some(573));
    assert_eq!(dp.connection, Some(Connection::Connected));
    assert_eq!(dp.encoder_enabled, Some(true));
    assert!(dp.modes_complete);
    assert_eq!(dp.modes.as_ref().unwrap().len(), 4);
    assert_eq!(
        dp.advertised_resolutions().collect::<Vec<_>>(),
        vec![
            Resolution {
                width: 1920,
                height: 1080
            },
            Resolution {
                width: 2560,
                height: 1440
            }
        ]
    );
    assert_eq!(
        dp.advertised_hdr,
        Some(HdrAdvertisement {
            traditional_sdr: true,
            traditional_hdr: false,
            pq: true,
            hlg: true,
            static_metadata_type1: true
        })
    );
    assert!(inv.connectors.iter().all(|c| c.active.is_none()));
    let hdmi = inv
        .connectors
        .iter()
        .find(|c| c.id.name == "HDMI-A-1")
        .unwrap();
    assert_eq!(hdmi.connection, Some(Connection::Disconnected));
    assert_eq!(hdmi.encoder_enabled, Some(false));
    assert_eq!(hdmi.modes.as_ref().unwrap().len(), 0);
    assert_eq!(hdmi.advertised_hdr, None);
    let writeback = inv
        .connectors
        .iter()
        .find(|c| c.role == Role::Writeback)
        .unwrap();
    assert_eq!(writeback.modes, None);
    assert!(!writeback.modes_complete);
}

struct Provider(Vec<ActiveOutput>);
impl ActiveOutputProvider for Provider {
    fn current(&self, id: &ConnectorId) -> Option<ActiveOutput> {
        self.0.iter().find(|a| &a.id == id).cloned()
    }
}
struct Wrong(ActiveOutput);
impl ActiveOutputProvider for Wrong {
    fn current(&self, _: &ConnectorId) -> Option<ActiveOutput> {
        Some(self.0.clone())
    }
}
#[test]
fn active_provider_requires_exact_identity_and_real_metadata() {
    let f = Fixture::new();
    let c = f.card("0000:07:00.0", 1);
    let p = f.connector(&c, "card1-DP-1", "4");
    fs::write(p.join("status"), "connected").unwrap();
    fs::write(p.join("modes"), "2560x1440\n1920x1080\n").unwrap();
    let _ = f.connector(&c, "card1-HDMI-A-1", "5");
    let mut inv = f.inventory();
    let id = inv
        .connectors
        .iter()
        .find(|c| c.id.name == "DP-1")
        .unwrap()
        .id
        .clone();
    let active = ActiveOutput {
        id: id.clone(),
        source: MetadataSource::WaylandCurrent,
        enabled: Some(true),
        resolution: Some(Resolution {
            width: 1920,
            height: 1080,
        }),
        refresh: Some(Refresh {
            millihertz: 59940,
            source: RefreshSource::CurrentMode,
        }),
        transform: Some(Transform::Normal),
        hdr: None,
    };
    let result = inv.apply_provider(&Provider(vec![active.clone()]));
    assert_eq!(
        result,
        ProviderResult {
            updated: 1,
            absent: 1,
            rejected: 0
        }
    );
    let dp = inv.connectors.iter().find(|c| c.id == id).unwrap();
    assert_eq!(dp.active, Some(active.clone()));
    // Wrong ID supplied for HDMI must not attach DP metadata to it.
    let result = inv.apply_provider(&Wrong(active.clone()));
    assert_eq!(result.rejected, 1);
    let mut invalid = active.clone();
    invalid.refresh.as_mut().unwrap().millihertz = 0;
    let result = inv.apply_provider(&Provider(vec![invalid]));
    assert_eq!(result.rejected, 1);
    assert!(inv.connectors.iter().all(|c| c.active.is_none()));
    let mut off = active.clone();
    off.enabled = Some(false);
    assert_eq!(inv.apply_provider(&Provider(vec![off])).rejected, 1);
    assert!(inv.connectors.iter().all(|c| c.active.is_none()));
    let mut old_object = active;
    old_object.id.object_id = Some(99);
    assert_eq!(inv.apply_provider(&Wrong(old_object)).rejected, 2);
}

#[test]
fn malformed_modes_hdr_links_and_duplicate_objects() {
    let f = Fixture::new();
    let c = f.card("0000:07:00.0", 1);
    let p = f.connector(&c, "card1-DP-1", "10");
    fs::write(p.join("modes"), "100x0\n65536x1\n80x60\nA\tB\n").unwrap();
    let mut invalid = edid(4, 1);
    invalid[139] = 1;
    fs::write(p.join("edid"), invalid).unwrap();
    let dup = f.connector(&c, "card1-DP-2", "10");
    fs::write(dup.join("status"), "connected").unwrap();
    fs::write(f.root.join("outside"), "secret-not-metadata").unwrap();
    std::os::unix::fs::symlink(
        f.root.join("outside"),
        f.root.join("sys/class/drm/card1-HDMI-A-1"),
    )
    .unwrap();
    let inv = f.inventory();
    assert!(!inv.complete);
    assert_eq!(inv.connectors.len(), 1);
    let dp = &inv.connectors[0];
    assert_eq!(dp.advertised_hdr, None);
    assert!(!dp.modes_complete);
    assert_eq!(
        dp.advertised_resolutions().collect::<Vec<_>>(),
        vec![Resolution {
            width: 80,
            height: 60
        }]
    );
    assert!(dp.connection.is_none() && dp.encoder_enabled.is_none() && dp.active.is_none());
}
#[test]
fn edid_hdr_unknown_on_bad_checksums_boundaries_or_no_cta() {
    let hdr = edid(4, 1);
    assert!(parse_hdr(&hdr).unwrap().pq);
    assert!(!parse_hdr(&hdr).unwrap().hlg);
    assert_eq!(parse_hdr(&hdr[..200]), None);
    assert_eq!(parse_hdr(&[0; 128]), None);
    let mut bad = hdr.clone();
    bad[128 + 2] = 6;
    sum_fix(&mut bad[128..]);
    assert_eq!(parse_hdr(&bad), None);
    let mut missing = hdr;
    missing[128] = 0x70;
    sum_fix(&mut missing[128..]);
    assert_eq!(parse_hdr(&missing), None);
}
#[test]
fn absent_and_bounded_modes() {
    let f = Fixture::new();
    assert!(f.inventory().complete && f.inventory().connectors.is_empty());
    let c = f.card("0000:07:00.0", 0);
    let p = f.connector(&c, "card0-DP-1", "1");
    fs::write(p.join("modes"), "x".repeat(MAX_MODE_BYTES as usize + 1)).unwrap();
    let inv = f.inventory();
    assert!(inv.connectors[0].modes.is_none());
    assert!(!inv.connectors[0].modes_complete);
    let text = (0..MAX_MODES + 1)
        .map(|i| format!("{}x100\n", i + 1))
        .collect::<String>();
    fs::write(p.join("modes"), text).unwrap();
    let inv = f.inventory();
    assert!(!inv.connectors[0].modes_complete);
    assert_eq!(inv.connectors[0].modes.as_ref().unwrap().len(), MAX_MODES);
    for i in 2..=MAX_CONNECTORS + 1 {
        f.connector(&c, &format!("card0-DP-{i}"), &i.to_string());
    }
    let inv = f.inventory();
    assert!(!inv.complete);
    assert_eq!(inv.connectors.len(), MAX_CONNECTORS);
}
