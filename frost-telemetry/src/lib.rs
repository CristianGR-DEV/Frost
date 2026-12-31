//! Linux telemetry. Memory sizes are bytes.
pub mod devices;
pub mod displays;
pub mod process;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy)]
pub struct CpuStat([u64; 8]);

/// Linux includes guest and guest_nice in user and nice already.
pub fn parse_cpu_stat(s: &str) -> Option<CpuStat> {
    let mut fields = s
        .lines()
        .map(str::split_whitespace)
        .find(|f| f.clone().next() == Some("cpu"))?;
    fields.next();
    let mut ticks = [0; 8];
    for (i, t) in ticks.iter_mut().enumerate() {
        match fields.next() {
            Some(v) => *t = v.parse().ok()?,
            None if i >= 4 => break,
            None => return None,
        }
    }
    Some(CpuStat(ticks))
}

impl CpuStat {
    /// Percentage busy, treating iowait as idle. Reject counter resets.
    pub fn busy_percent_since(self, old: Self) -> Option<f64> {
        let (mut total, mut busy) = (0u128, 0u128);
        for (i, (a, b)) in self.0.into_iter().zip(old.0).enumerate() {
            let d = a.checked_sub(b)? as u128;
            total += d;
            if i != 3 && i != 4 {
                busy += d;
            }
        }
        (total > 0).then(|| 100. * busy as f64 / total as f64)
    }
}

#[derive(Default, Debug)]
pub struct Memory {
    pub total: Option<u64>,
    pub available: Option<u64>,
    pub used: Option<u64>,
}
pub fn parse_meminfo(s: &str) -> Memory {
    let bytes = |key: &str| {
        let mut f = s
            .lines()
            .find_map(|l| l.strip_prefix(key))?
            .split_whitespace();
        let n = f.next()?.parse::<u64>().ok()?;
        if f.next() != Some("kB") || f.next().is_some() {
            return None;
        }
        n.checked_mul(1024)
    };
    let total = bytes("MemTotal:");
    let available = bytes("MemAvailable:");
    Memory {
        total,
        available,
        used: total.and_then(|t| t.checked_sub(available?)),
    }
}

#[derive(Debug)]
pub struct Temperature {
    pub sensor: String,
    pub label: Option<String>,
    pub millidegrees_c: Option<i64>,
}
#[derive(Debug, Default)]
pub struct Gpu {
    pub busy_percent: Option<u8>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    pub temperatures: Option<Vec<Temperature>>,
}

fn read(p: PathBuf) -> Option<String> {
    let s = fs::read_to_string(p).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}
fn entries(p: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
}
fn valid_bdf(s: &str) -> bool {
    matches!(
        s.as_bytes(),
        [
            _,
            _,
            _,
            _,
            b':',
            _,
            _,
            b':',
            b'0' | b'1',
            _,
            b'.',
            b'0'..=b'7'
        ]
    ) && s
        .bytes()
        .enumerate()
        .all(|(i, b)| matches!(i, 4 | 7 | 10) || b.is_ascii_hexdigit())
}
/// Root contains proc/ and sys/. BDF must include the PCI domain.
pub struct Reader(pub PathBuf);
impl Reader {
    /// Resolve a unique AMD display controller from DRM, never assume card0.
    /// Ambiguous multi-GPU setups should report unavailable rather than a guess.
    pub fn amd_display(&self) -> Option<String> {
        let mut cards = entries(&self.0.join("sys/class/drm")).filter_map(|card| {
            let index = card.file_name()?.to_str()?.strip_prefix("card")?;
            if index.is_empty() || !index.bytes().all(|n| n.is_ascii_digit()) {
                return None;
            }
            let dev = fs::canonicalize(card.join("device")).ok()?;
            if !read(dev.join("vendor"))?.eq_ignore_ascii_case("0x1002") {
                return None;
            }
            let bdf = dev.file_name()?.to_str()?;
            valid_bdf(bdf).then(|| bdf.to_owned())
        });
        let first = cards.next()?;
        cards.all(|bdf| bdf == first).then_some(first)
    }

    pub fn cpu(&self) -> Option<CpuStat> {
        parse_cpu_stat(&read(self.0.join("proc/stat"))?)
    }
    pub fn memory(&self) -> Memory {
        read(self.0.join("proc/meminfo"))
            .map(|s| parse_meminfo(&s))
            .unwrap_or_default()
    }
    pub fn gpu(&self, bdf: &str) -> Option<Gpu> {
        if !valid_bdf(bdf) {
            return None;
        }
        let p = self
            .0
            .join("sys/bus/pci/devices")
            .join(bdf.to_ascii_lowercase());
        if !p.is_dir() {
            return None;
        }
        let mut temps = Vec::new();
        for h in entries(&p.join("hwmon")) {
            for file in entries(&h) {
                let Some(name) = file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix("_input"))
                else {
                    continue;
                };
                if !name
                    .strip_prefix("temp")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                {
                    continue;
                }
                temps.push(Temperature {
                    sensor: format!("{}/{}", h.file_name()?.to_string_lossy(), name),
                    label: read(h.join(format!("{name}_label"))),
                    millidegrees_c: read(file).and_then(|s| s.parse().ok()),
                });
            }
        }
        temps.sort_by(|a, b| a.sensor.cmp(&b.sensor));
        Some(Gpu {
            busy_percent: read(p.join("gpu_busy_percent"))
                .and_then(|s| s.parse().ok())
                .filter(|v| *v <= 100),
            vram_used: read(p.join("mem_info_vram_used")).and_then(|s| s.parse().ok()),
            vram_total: read(p.join("mem_info_vram_total")).and_then(|s| s.parse().ok()),
            temperatures: (!temps.is_empty()).then_some(temps),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guest_delta() {
        let a = parse_cpu_stat("cpu 10 5 5 80 0 0 0 0 1 1").unwrap();
        let b = parse_cpu_stat("cpu 20 10 10 150 10 0 0 0 9 4\ncpu0 0 0 0 0").unwrap();
        assert_eq!(b.busy_percent_since(a), Some(20.));
        assert_eq!(a.busy_percent_since(a), None);
        assert_eq!(a.busy_percent_since(b), None);
    }
    #[test]
    fn malformed_cpu() {
        for s in ["cpu0 1 2 3 4", "cpu 1 2", "cpu 1 x 2 3"] {
            assert!(parse_cpu_stat(s).is_none())
        }
    }
    #[test]
    fn ram() {
        let m = parse_meminfo("MemTotal: 20 kB\nMemFree: 1 kB\nMemAvailable: 8 kB");
        assert_eq!(m.used, Some(12 * 1024));
        assert_eq!(m.available, Some(8192));
    }
    #[test]
    fn missing_ram() {
        for s in ["MemFree: 1 kB", "MemAvailable: x kB", "MemAvailable: 3 MB"] {
            assert_eq!(parse_meminfo(s).available, None);
            assert_eq!(parse_meminfo(s).used, None);
        }
    }
    #[test]
    fn bdf_and_bytes() {
        let root = std::env::temp_dir().join(format!("frost-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let r = Reader(root.clone());
        let devices = root.join("sys/bus/pci/devices");
        let p = devices.join("0000:0a:00.0");
        let h = p.join("hwmon/hwmon2");
        fs::create_dir_all(&h).unwrap();
        fs::write(h.join("temp1_label"), "edge\n").unwrap();
        fs::write(h.join("temp1_input"), "42500").unwrap();
        fs::write(p.join("mem_info_vram_used"), "4294967297\n").unwrap();
        fs::write(p.join("mem_info_vram_total"), "8589934592").unwrap();
        fs::write(p.join("gpu_busy_percent"), "0").unwrap();
        let other = devices.join("0000:01:00.0");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("gpu_busy_percent"), "101").unwrap();
        fs::write(other.join("mem_info_vram_used"), "bad").unwrap();
        let g = r.gpu("0000:0A:00.0").unwrap();
        assert_eq!(g.busy_percent, Some(0));
        assert_eq!(g.vram_used, Some(4294967297));
        assert_eq!(g.vram_total, Some(8589934592));
        let t = &g.temperatures.unwrap()[0];
        assert_eq!(t.label.as_deref(), Some("edge"));
        assert_eq!(t.millidegrees_c, Some(42500));
        let g = r.gpu("0000:01:00.0").unwrap();
        assert!(
            g.busy_percent.is_none()
                && g.vram_used.is_none()
                && g.vram_total.is_none()
                && g.temperatures.is_none()
        );
        assert!(r.gpu("../").is_none() && r.gpu("0000:02:00.0").is_none());
        #[cfg(unix)]
        {
            let drm = root.join("sys/class/drm");
            fs::create_dir_all(drm.join("card3")).unwrap();
            std::os::unix::fs::symlink(&p, drm.join("card3/device")).unwrap();
            assert!(r.amd_display().is_none());
            fs::write(p.join("vendor"), "0x1002").unwrap();
            assert_eq!(r.amd_display().as_deref(), Some("0000:0a:00.0"));
            fs::create_dir_all(drm.join("card7")).unwrap();
            fs::write(other.join("vendor"), "0x1002").unwrap();
            std::os::unix::fs::symlink(&other, drm.join("card7/device")).unwrap();
            assert!(r.amd_display().is_none());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
