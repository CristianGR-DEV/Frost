use super::*;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "frost-inventory-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join("sys/class/drm")).unwrap();
        fs::create_dir_all(root.join("sys/bus/pci/devices")).unwrap();
        Self { root }
    }
    fn reader(&self) -> Reader {
        Reader(self.root.clone())
    }
    fn pci(&self, bdf: &str, vendor: &str, device: &str) -> PathBuf {
        let path = self.root.join("sys/devices/pci0000:00").join(bdf);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("vendor"), vendor).unwrap();
        fs::write(path.join("device"), device).unwrap();
        std::os::unix::fs::symlink(&path, self.root.join("sys/bus/pci/devices").join(bdf)).unwrap();
        path
    }
    fn node(&self, name: &str, device: &Path, devnum: &str) {
        let dir = device.join("drm").join(name);
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(device, dir.join("device")).unwrap();
        fs::write(dir.join("dev"), devnum).unwrap();
        std::os::unix::fs::symlink(&dir, self.root.join("sys/class/drm").join(name)).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn amd_intel_inventory_groups_and_selects_exact_identity() {
    let f = Fixture::new();
    let amd = f.pci("0000:07:00.0", "0x1002\n", "0x73df\n");
    let intel = f.pci("0000:00:02.0", "0x8086", "0x46a6");
    for (name, path, num) in [
        ("card4", &amd, "226:4"),
        ("renderD129", &amd, "226:129"),
        ("card9", &amd, "226:9"),
        ("card3", &intel, "226:3"),
        ("renderD128", &intel, "226:128"),
    ] {
        f.node(name, path, num);
    }
    fs::create_dir(f.root.join("sys/class/drm/card4-HDMI-A-1")).unwrap();
    let driver = f.root.join("sys/bus/pci/drivers/amdgpu");
    fs::create_dir_all(&driver).unwrap();
    std::os::unix::fs::symlink(&driver, amd.join("driver")).unwrap();
    fs::write(amd.join("product_name"), "Radeon RX sample\n").unwrap();
    fs::write(amd.join("mem_info_vram_total"), "12884901888").unwrap();
    fs::write(amd.join("mem_info_vram_used"), "4294967297").unwrap();
    fs::write(amd.join("gpu_busy_percent"), "0\n").unwrap();
    let h = amd.join("hwmon/hwmon0");
    fs::create_dir_all(&h).unwrap();
    fs::write(h.join("temp1_input"), "51000").unwrap();
    fs::write(h.join("temp1_label"), "edge").unwrap();
    let r = f.reader();
    let mut inv = r.gpu_inventory();
    assert!(inv.complete);
    assert_eq!(inv.devices.len(), 2);
    let a = inv
        .devices
        .iter()
        .find(|d| d.bdf() == Some("0000:07:00.0"))
        .unwrap();
    assert_eq!(a.vendor_id, Some(0x1002));
    assert_eq!(a.device_id, Some(0x73df));
    assert_eq!(a.driver.as_deref(), Some("amdgpu"));
    assert_eq!(a.product_name.as_deref(), Some("Radeon RX sample"));
    assert_eq!(a.vram_total, Some(12884901888));
    assert_eq!(a.kind, GpuKind::Unknown);
    assert_eq!(a.card_nodes().count(), 2);
    let n = a.render_nodes().next().unwrap();
    assert_eq!(n.major_minor, Some((226, 129)));
    assert_eq!(n.path(), PathBuf::from("/dev/dri/renderD129"));
    assert!(matches!(
        inv.select(Select::Auto),
        Selection::Cpu(Fallback::Ambiguous)
    ));
    assert!(matches!(inv.select(Select::Device(&a.id)),Selection::Candidate(d) if d.id==a.id));
    let m = r.gpu_metrics_for(a).unwrap();
    assert_eq!(m.gpu.busy_percent, Some(0));
    assert_eq!(m.gpu.vram_used, Some(4294967297));
    assert!(m.sensors_complete);
    assert_eq!(m.gpu.temperatures.unwrap()[0].millidegrees_c, Some(51000));
    let i = inv
        .devices
        .iter()
        .find(|d| d.bdf() == Some("0000:00:02.0"))
        .unwrap();
    assert_eq!(i.vendor_id, Some(0x8086));
    assert_eq!(i.kind, GpuKind::Unknown);
    let m = r.gpu_metrics_for(i).unwrap();
    assert!(m.sensors_complete);
    assert!(
        m.gpu.busy_percent.is_none() && m.gpu.vram_total.is_none() && m.gpu.temperatures.is_none()
    );
    let a_id = a.id.clone();
    let i_id = i.id.clone();
    assert!(inv.annotate_backend_kind(&a_id, GpuKind::Discrete));
    assert!(inv.annotate_backend_kind(&i_id, GpuKind::Integrated));
    assert!(!inv.annotate_backend_kind(&DeviceId::Pci("0000:99:00.0".into()), GpuKind::Integrated));
    assert!(
        matches!(inv.select(Select::Device(&a_id)),Selection::Candidate(d) if d.kind==GpuKind::Discrete)
    );
    assert!(
        matches!(inv.select(Select::Device(&i_id)),Selection::Candidate(d) if d.kind==GpuKind::Integrated)
    );
}

#[test]
fn no_gpu_or_display_only_and_non_pci() {
    let f = Fixture::new();
    let r = f.reader();
    let inv = r.gpu_inventory();
    assert!(inv.complete && inv.devices.is_empty());
    assert!(matches!(
        inv.select(Select::Auto),
        Selection::Cpu(Fallback::NoRenderNodes)
    ));
    assert!(matches!(
        inv.select(Select::Cpu),
        Selection::Cpu(Fallback::RequestedCpu)
    ));
    let p = f.root.join("sys/devices/platform/simple-framebuffer.0");
    fs::create_dir_all(&p).unwrap();
    f.node("card0", &p, "226:0");
    let inv = r.gpu_inventory();
    assert_eq!(inv.devices.len(), 1);
    let id = inv.devices[0].id.clone();
    assert!(matches!(id, DeviceId::NonPci(_)));
    assert!(matches!(
        inv.select(Select::Device(&id)),
        Selection::Cpu(Fallback::DisplayOnly)
    ));
    // Non-PCI render driver can be an honest candidate without a made-up BDF.
    let p = f.root.join("sys/devices/platform/0000:11:00.0");
    fs::create_dir_all(&p).unwrap();
    f.node("renderD200", &p, "226:200");
    let inv = r.gpu_inventory();
    assert!(inv.complete);
    assert!(
        matches!(inv.select(Select::Auto),Selection::Candidate(d) if d.bdf().is_none() && d.vendor_id.is_none())
    );
    assert!(matches!(
        inv.select(Select::Device(&DeviceId::Pci("0000:11:00.0".into()))),
        Selection::Cpu(Fallback::MissingDevice)
    ));
}

#[test]
fn malformed_fields_escaped_links_and_stale_identity() {
    let f = Fixture::new();
    let r = f.reader();
    let amd = f.pci("0000:01:00.0", "bogus", "0x73df00");
    fs::write(amd.join("gpu_busy_percent"), "101").unwrap();
    // A symlink escaping sysfs is ignored even inside fake root. It must not
    // leak a value into telemetry or make a candidate appear supported.
    fs::write(f.root.join("outside"), "99999").unwrap();
    std::os::unix::fs::symlink(f.root.join("outside"), amd.join("mem_info_vram_total")).unwrap();
    fs::write(amd.join("mem_info_vram_used"), "9".repeat(513)).unwrap();
    f.node("renderD128", &amd, "wrong:1");
    std::os::unix::fs::symlink(f.root.join("outside"), f.root.join("sys/class/drm/card1")).unwrap();
    let inv = r.gpu_inventory();
    assert!(!inv.complete);
    assert_eq!(inv.devices.len(), 1);
    let d = &inv.devices[0];
    assert_eq!(d.vendor_id, None);
    assert_eq!(d.device_id, None);
    assert_eq!(d.vram_total, None);
    assert_eq!(d.render_nodes().next().unwrap().major_minor, None);
    assert!(matches!(
        inv.select(Select::Auto),
        Selection::Cpu(Fallback::IncompleteInventory)
    ));
    let m = r.gpu_metrics_for(d).unwrap();
    assert_eq!(m.gpu.vram_total, None);
    assert_eq!(m.gpu.vram_used, None);
    assert_eq!(m.gpu.busy_percent, None);
    fs::write(amd.join("vendor"), "0x1002").unwrap();
    fs::write(amd.join("device"), "0x73df").unwrap();
    let inv = r.gpu_inventory();
    let d = &inv.devices[0];
    fs::write(amd.join("device"), "0x1234").unwrap();
    assert!(r.gpu_metrics_for(d).is_none());
}

#[test]
fn confines_root_and_bounds_inventory_sensors() {
    let f = Fixture::new();
    let r = f.reader();
    let p = f.pci("0000:01:00.0", "0x1002", "0x73df");
    for i in 0..MAX_NODES + 1 {
        f.node(&format!("card{i}"), &p, &format!("226:{i}"));
    }
    let inv = r.gpu_inventory();
    assert!(!inv.complete);
    assert_eq!(inv.devices[0].nodes.len(), MAX_NODES);
    let h = p.join("hwmon/hwmon0");
    fs::create_dir_all(&h).unwrap();
    for i in 1..=MAX_SENSORS + 1 {
        fs::write(h.join(format!("temp{i}_input")), "42500").unwrap();
    }
    let m = r.gpu_metrics_for(&inv.devices[0]).unwrap();
    assert!(!m.sensors_complete);
    assert_eq!(m.gpu.temperatures.unwrap().len(), MAX_SENSORS);
    let root2 = Fixture::new();
    fs::remove_dir_all(root2.root.join("sys")).unwrap();
    std::os::unix::fs::symlink(f.root.join("sys"), root2.root.join("sys")).unwrap();
    let inv = root2.reader().gpu_inventory();
    assert!(!inv.complete && inv.devices.is_empty());
}

#[test]
fn missing_sysfs_and_invalid_node_names() {
    let f = Fixture::new();
    let r = f.reader();
    fs::create_dir(f.root.join("sys/class/drm/renderD42949672960")).unwrap();
    fs::create_dir(f.root.join("sys/class/drm/card000")).unwrap();
    let inv = r.gpu_inventory();
    assert!(!inv.complete && inv.devices.is_empty());
    fs::remove_dir_all(f.root.join("sys/class/drm")).unwrap();
    let inv = r.gpu_inventory();
    assert!(!inv.complete && inv.devices.is_empty());
}
