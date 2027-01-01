//! Version 4 adds software cadence limit and independent adaptive FPS target.
//! Version 3 saves the preferred chord only. Permission is never restored.
//! Version 2 adds an explicit rule per profile. V1 text is always manual.
//! Format: tab-separated fields. Free text is hex UTF-8. Filter and
//! source indices are stable v1 IDs; migrate before reordering their lists.
use crate::{cadence_ui::Rate, hotkey::Key};
use crate::{gpu_choice::Choice as GpuChoice, hud, profile_match::Rule, App, Profile, Resolution, FG, MODE, SCALE, SOURCE};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const LIMIT: usize = 64;
const MAX_BYTES: u64 = 1024 * 1024;
const VERSION: &str = "frost-profiles-v7";
const V6: &str = "frost-profiles-v6";
const GPU_VERSION: &str = "frost-gpu-v1";
const V5: &str = "frost-profiles-v5";
const V4: &str = "frost-profiles-v4";
const V3: &str = "frost-profiles-v3";
const V2: &str = "frost-profiles-v2";
const LEGACY: &str = "frost-profiles-v1";

fn location(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = xdg
        .filter(|p| p.is_absolute())
        .or_else(|| home.filter(|p| p.is_absolute()).map(|p| p.join(".config")))?;
    Some(base.join("frost/profiles.conf"))
}
#[cfg(test)]
pub fn path() -> Option<PathBuf> {
    None
}
#[cfg(not(test))]
pub fn path() -> Option<PathBuf> {
    location(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}
fn encode(text: &str) -> String {
    use std::fmt::Write;
    text.bytes().fold(String::new(), |mut s, b| {
        write!(&mut s, "{b:02x}").unwrap();
        s
    })
}
fn decode(text: &str, limit: usize) -> Option<String> {
    if text.len() > limit * 8
        || !text.len().is_multiple_of(2)
        || !text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let value = String::from_utf8(bytes).ok()?;
    (value.chars().count() <= limit).then_some(value)
}
fn serialize(key: Key, profiles: &[Profile], selected: usize) -> String {
    use std::fmt::Write;
    let mut text = format!("{VERSION}\t{key}\t{selected}\n");
    let id = |options: &[&str], v: &str| {
        options
            .iter()
            .position(|&s| s == v)
            .expect("profile option")
    };
    for (index, p) in profiles.iter().enumerate() {
        let flags: String = p
            .metrics
            .iter()
            .map(|&on| if on { '1' } else { '0' })
            .collect();
        writeln!(
            &mut text,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            encode(&p.name),
            encode(&p.program),
            id(&FG, p.fg),
            id(&SCALE, p.scale),
            id(&MODE, p.mode),
            p.factor,
            p.processing_percent.map_or_else(
                || p.resolution.height.to_string(),
                |q| format!("pct:{q}:{}", p.resolution.height)
            ),
            id(&SOURCE, p.source),
            u8::from(p.hud),
            flags,
            match (index, p.automatic, p.rule) {
                (0, true, _) => "auto",
                (2.., _, Rule::Class) => "class",
                (2.., _, Rule::Executable) => "exe",
                _ => "manual",
            },
            p.pace_limit.value(),
            p.adaptive_target.value(),
            crate::hud_layout::Preset::ALL
                .iter()
                .position(|v| *v == p.hud_config.preset)
                .unwrap(),
            crate::hud_layout::Position::ALL
                .iter()
                .position(|v| *v == p.hud_config.position)
                .unwrap(),
            p.hud_config.scale_percent,
            p.hud_config.opacity_percent,
            p.hud_config.custom.0,
            u8::from(p.generation_policy == crate::live::GenerationPolicy::MaximizeCopies)
        )
        .unwrap();
    }
    text
}
fn parse(text: &str) -> Option<(Vec<Profile>, usize, Key)> {
    let mut lines = text.lines();
    let (version, index) = lines.next()?.split_once('\t')?;
    let (key, index) = match version {
        VERSION | V6 | V5 | V4 | V3 => {
            let (k, i) = index.split_once('\t')?;
            (Key::ALL.into_iter().find(|key| key.to_string() == k)?, i)
        }
        LEGACY | V2 => (Key::default(), index),
        _ => return None,
    };
    let selected = index.parse::<usize>().ok()?;
    let mut profiles = Vec::new();
    for line in lines {
        if profiles.len() >= LIMIT {
            return None;
        }
        let mut f = line.split('\t');
        let mut p = Profile::new(&decode(f.next()?, 40)?);
        p.program = decode(f.next()?, 1024)?;
        p.fg = *FG.get(f.next()?.parse::<usize>().ok()?)?;
        p.scale = *SCALE.get(f.next()?.parse::<usize>().ok()?)?;
        p.mode = *MODE.get(f.next()?.parse::<usize>().ok()?)?;
        p.factor = f.next()?.parse().ok()?;
        p.processing_percent = None;
        let size = f.next()?;
        let height = if matches!(version, VERSION | V6) && size.starts_with("pct:") {
            let (q, h) = size.strip_prefix("pct:")?.split_once(':')?;
            let q = q.parse::<u8>().ok()?;
            if ![50, 67, 75, 85, 100].contains(&q) {
                return None;
            }
            p.processing_percent = Some(q);
            h
        } else {
            size
        };
        p.resolution = match height {
            "360" => Resolution::SD,
            "720" => Resolution::HD,
            _ => return None,
        };
        p.source = *SOURCE.get(f.next()?.parse::<usize>().ok()?)?;
        p.hud = match f.next()? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let mask = f.next()?;
        if version != LEGACY {
            match (profiles.len(), f.next()?) {
                (0, "auto") => p.automatic = true,
                (2.., "exe") => p.rule = Rule::Executable,
                (2.., "class") => p.rule = Rule::Class,
                (_, "manual") => {}
                _ => return None,
            }
        }
        if matches!(version, VERSION | V6 | V5 | V4) {
            p.pace_limit = Rate::from_u16(f.next()?.parse().ok()?)?;
            p.adaptive_target = Rate::from_u16(f.next()?.parse().ok()?)?;
        }
        if matches!(version, VERSION | V6 | V5) {
            use crate::hud_layout::{MetricId, MetricMask, Position, Preset};
            p.hud_config.preset = *Preset::ALL.get(f.next()?.parse::<usize>().ok()?)?;
            p.hud_config.position = *Position::ALL.get(f.next()?.parse::<usize>().ok()?)?;
            p.hud_config.scale_percent = f.next()?.parse().ok()?;
            p.hud_config.opacity_percent = f.next()?.parse().ok()?;
            p.hud_config.custom = MetricMask(f.next()?.parse().ok()?);
            if !(65..=200).contains(&p.hud_config.scale_percent)
                || !(20..=100).contains(&p.hud_config.opacity_percent)
                || p.hud_config.custom.0 & !(if version == VERSION { MetricMask::VALID_BITS } else { (1 << MetricId::ALL.len()) - 1 }) != 0
                || p.hud != (p.hud_config.preset != Preset::Off)
            {
                return None;
            }
            if version != VERSION {
                p.hud_config.custom = p.hud_config.custom.migrate_legacy_custom();
            }
            p.generation_policy = match f.next()? {
                "0" => crate::live::GenerationPolicy::PreserveSource,
                "1" => crate::live::GenerationPolicy::MaximizeCopies,
                _ => return None,
            };
        } else {
            p.hud_config.preset = if p.hud {
                crate::hud_layout::Preset::Fps
            } else {
                crate::hud_layout::Preset::Off
            };
        }
        if mask.len() != hud::COUNT || f.next().is_some() {
            return None;
        }
        for (dst, b) in p.metrics.iter_mut().zip(mask.bytes()) {
            *dst = match b {
                b'1' => true,
                b'0' => false,
                _ => return None,
            };
        }
        if !matches!(version, VERSION | V6 | V5) && p.hud {
            p.hud_config.preset = crate::hud_layout::Preset::Custom;
            p.hud_config.custom = p.hud_config.custom.migrate_legacy_custom();
            use crate::hud_layout::MetricId::*;
            for (i, id) in [
                (4, Drops),
                (5, GpuP50),
                (6, Cpu),
                (7, Gpu),
                (8, Ram),
                (9, Vram),
                (10, GpuTemp),
                (11, CopyP50),
            ] {
                p.hud_config.custom.set(id, p.metrics[i]);
            }
        }
        p.normalize();
        profiles.push(p);
    }
    if profiles.len() < 2 {
        return None;
    }
    for (p, name) in profiles.iter_mut().zip(["Global", "Demo"]) {
        p.name = name.into();
        p.program.clear();
    }
    let selected = if selected < profiles.len() {
        selected
    } else {
        0
    };
    Some((profiles, selected, key))
}

// This global preference is separate from application profiles since the
// same GPU is used for all Frost work. Old profiles need no migration.
fn serialize_gpu(choice: GpuChoice) -> String {
    format!("{GPU_VERSION}\t{}\n", choice.encode())
}
fn parse_gpu(text: &str) -> Option<GpuChoice> {
    let (version, value) = text.strip_suffix('\n')?.split_once('\t')?;
    if version != GPU_VERSION {
        return None;
    }
    GpuChoice::decode(value)
}

fn read(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(text)
}
fn write(path: &Path, text: &str) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let temp = parent.join(format!(
        ".profiles-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[derive(Default)]
pub struct Store {
    file: Option<PathBuf>,
    warning: Option<&'static str>,
    gpu_file: Option<PathBuf>,
    gpu_warning: Option<&'static str>,
}
impl Store {
    pub fn gpu_status(&self) -> &'static str {
        self.gpu_warning.unwrap_or(if self.gpu_file.is_some() {
            "Preferencia global guardada localmente."
        } else {
            "Preferencia GPU solo durante esta sesión."
        })
    }
    pub fn save_gpu(&mut self, choice: GpuChoice) {
        if let Some(path) = &self.gpu_file {
            self.gpu_warning = write(path, &serialize_gpu(choice))
                .err()
                .map(|_| "No se pudo guardar la preferencia GPU. Cambios en memoria.");
        }
    }
    pub fn status(&self) -> &'static str {
        self.warning.unwrap_or(if self.file.is_some() {
            "Guardado local automático."
        } else {
            "Solo durante esta sesión."
        })
    }
    pub fn save(&mut self, key: Key, profiles: &[Profile], selected: usize) {
        if let Some(path) = &self.file {
            self.warning = write(path, &serialize(key, profiles, selected))
                .err()
                .map(|_| "No se pudo guardar. Cambios en memoria.");
        }
    }
}
impl App {
    fn load_gpu_settings(&mut self, path: PathBuf) {
        match read(&path) {
            Ok(text) => {
                self.gpu.choice = parse_gpu(&text);
                if self.gpu.choice.is_none() {
                    self.store.gpu_warning = Some(
                        "gpu.conf no válido. Se conserva hasta elegir una GPU explícitamente.",
                    );
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                self.gpu.choice = None;
                self.store.gpu_warning =
                    Some("No se pudo leer gpu.conf. Elige la GPU para esta sesión.");
                return;
            }
        }
        self.store.gpu_file = Some(path);
    }

    pub fn load_settings(&mut self, path: Option<PathBuf>) {
        let Some(file) = path else { return };
        self.load_gpu_settings(file.with_file_name("gpu.conf"));
        match read(&file) {
            Ok(text) => {
                if let Some((profiles, index, key)) = parse(&text) {
                    self.shortcut.key = key;
                    self.profiles = profiles;
                    self.selected = index;
                } else {
                    self.store.warning =
                        Some("profiles.conf no válido o incompatible. Se conserva sin cambios.");
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                self.store.warning = Some("Error al leer perfiles. Solo en memoria.");
                return;
            }
        }
        self.store.file = Some(file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_match::Rule;
    use crate::Message::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn gpu_preference_is_separate_and_strict() {
        use frost_vulkan_demo::adapters::DeviceKey;
        let pin = GpuChoice::Pinned(DeviceKey {
            device_uuid: [1; 16],
            driver_uuid: [2; 16],
        });
        for choice in [GpuChoice::Automatic, pin] {
            assert_eq!(parse_gpu(&serialize_gpu(choice)), Some(choice));
        }
        for invalid in [
            "",
            "frost-gpu-v2\tauto\n",
            "frost-gpu-v1\tauto",
            "frost-gpu-v1\tauto\nextra\n",
            "frost-gpu-v1\t00:00\n",
        ] {
            assert_eq!(parse_gpu(invalid), None);
        }
        let root = std::env::temp_dir().join(format!(
            "frost-gpu-settings-{}", std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let file = root.join("profiles.conf");
        let gpu_file = root.join("gpu.conf");
        let open = || {
            let mut a = App::new();
            a.load_settings(Some(file.clone()));
            a
        };
        let a = open();
        assert_eq!(a.gpu.choice, Some(GpuChoice::Automatic));
        assert!(!gpu_file.exists());
        fs::write(&gpu_file, serialize_gpu(pin)).unwrap();
        assert_eq!(open().gpu.choice, Some(pin));
        fs::write(&gpu_file, "invalid").unwrap();
        let mut a = open();
        assert_eq!(a.gpu.choice, None);
        a.update(Add);
        assert_eq!(read(&gpu_file).unwrap(), "invalid");
        a.update(GpuSelected(GpuChoice::Automatic));
        assert_eq!(read(&gpu_file).unwrap(), serialize_gpu(GpuChoice::Automatic));
        assert_eq!(fs::metadata(&gpu_file).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn paths() {
        assert_eq!(
            location(Some("/tmp/config".into()), None),
            Some("/tmp/config/frost/profiles.conf".into())
        );
        assert_eq!(
            location(Some("relative".into()), Some("/tmp/home".into())),
            Some("/tmp/home/.config/frost/profiles.conf".into())
        );
        assert!(location(None, None).is_none());
    }
    fn old_row(line: &str, fields: usize) -> String {
        let mut f: Vec<_> = line.split('\t').take(fields).collect();
        if let Some(value) = f[6].strip_prefix("pct:") {
            f[6] = value.split_once(':').unwrap().1;
        }
        f.join("\t")
    }
    #[test]
    fn processing_profile_v5_migration_and_v7_roundtrip() {
        let mut a = App::new();
        a.update(Resolution(crate::Resolution::HD));
        let data = serialize(Key::default(), &a.profiles, 0);
        let old = data.replacen(VERSION, V5, 1);
        let (p, _, _) = parse(&old).unwrap();
        assert_eq!(p[0].processing_percent, None);
        assert_eq!(p[0].resolution, crate::Resolution::HD);
        for percent in [50, 67, 75, 85, 100] {
            a.update(ProcessingPercent(percent));
            let new = serialize(Key::default(), &a.profiles, 0);
            let (p, _, _) = parse(&new).unwrap();
            assert_eq!(p[0].processing_percent, Some(percent));
            assert_eq!(p[0].resolution, crate::Resolution::HD);
            assert!(parse(&new.replace(&format!("pct:{percent}:"), "pct:101:")).is_none());
        }
    }
    #[test]
    fn hud_v5_v6_migration_and_v7_exact_selection() {
        use crate::hud_layout::{MetricId, MetricMask, Preset};
        let mut a = App::new();
        a.update(HudPreset(Preset::Custom));
        a.profiles[0].hud_config.custom = MetricMask(0);
        a.profiles[0].hud_config.custom.set(MetricId::Ram, true);
        let fresh = serialize(Key::default(), &a.profiles, 0);
        let old6 = fresh.replacen(VERSION, V6, 1);
        let old5 = old6.replacen(V6, V5, 1).replace("pct:50:360", "360");
        for old in [old6, old5] {
            let (profiles, _, _) = parse(&old).unwrap();
            assert!(profiles[0].hud_config.custom.contains(MetricId::Source));
            assert!(profiles[0].hud_config.custom.contains(MetricId::Ram));
        }
        let (profiles, _, _) = parse(&fresh).unwrap();
        assert!(!profiles[0].hud_config.custom.contains(MetricId::Source));
        assert!(profiles[0].hud_config.custom.contains(MetricId::Ram));
        a.update(HudGraphs(true));
        let with_graphs = serialize(Key::default(), &a.profiles, 0);
        let (profiles, _, _) = parse(&with_graphs).unwrap();
        assert!(profiles[0].hud_config.custom.graphs());
        assert!(parse(&with_graphs.replacen(VERSION, V6, 1)).is_none());
    }
    #[test]
    fn migrate_v1_without_opt_in() {
        let mut a = App::new();
        a.update(Add);
        a.update(Program("/opt/Game".into()));
        let mut old = format!("{LEGACY}\t2\n");
        for line in serialize(Key::default(), &a.profiles, 2).lines().skip(1) {
            old.push_str(&old_row(line, 10));
            old.push('\n');
        }
        let (mut profiles, index, _) = parse(&old).unwrap();
        assert_eq!(index, 2);
        assert!(profiles
            .iter()
            .all(|p| p.rule == Rule::Manual && !p.automatic));
        assert_eq!(profiles[2].program, "/opt/Game");
        profiles[0].automatic = true;
        profiles[2].rule = Rule::Executable;
        let saved = serialize(Key::default(), &profiles, 0);
        let (profiles, _, _) = parse(&saved).unwrap();
        assert!(profiles[0].automatic);
        assert_eq!(profiles[2].rule, Rule::Executable);
        assert!(parse(&saved.replace("exe", "bad")).is_none());
    }
    #[test]
    fn migrate_shortcut_v2() {
        let a = App::new();
        let data = serialize(Key::F12, &a.profiles, 1);
        assert_eq!(parse(&data).unwrap().2, Key::F12);
        let mut old = format!("{V2}\t1\n");
        for line in data.lines().skip(1) {
            old.push_str(&old_row(line, 11));
            old.push('\n');
        }
        let (_, index, key) = parse(&old).unwrap();
        assert_eq!((index, key), (1, Key::default()));
        assert!(parse(&data.replace("F12", "bad")).is_none());
    }
    #[test]
    fn migrate_v3_and_preserve_advanced_cadence_preferences() {
        let mut a = App::new();
        a.update(Generation(FG[4]));
        a.update(PaceLimit(Rate::from_u16(144).unwrap()));
        a.update(AdaptiveTarget(Rate::from_u16(90).unwrap()));
        let data = serialize(Key::F12, &a.profiles, 0);
        let (profiles, _, _) = parse(&data).unwrap();
        assert_eq!(profiles[0].fg, FG[4]);
        assert_eq!(profiles[0].pace_limit.value(), 144);
        assert_eq!(profiles[0].adaptive_target.value(), 90);
        let mut old = format!("{V3}\t{}\t0\n", Key::F12);
        for line in data.lines().skip(1) {
            old.push_str(&old_row(line, 11));
            old.push('\n');
        }
        let (profiles, _, key) = parse(&old).unwrap();
        assert_eq!(key, Key::F12);
        assert_eq!(profiles[0].pace_limit, Rate::DEFAULT_LIMIT);
        assert_eq!(profiles[0].adaptive_target, Rate::DEFAULT_TARGET);
        assert!(parse(&data.replace("\t144\t90\t", "\t361\t90\t")).is_none());
    }
    #[test]
    fn stable_filter_ids_and_cpu_filter_preferences() {
        let mut a = App::new();
        for (index, label) in [SCALE[0], SCALE[1], SCALE[2], SCALE[3], SCALE[4], SCALE[5]]
            .into_iter()
            .enumerate()
        {
            a.update(Scale(label));
            let saved = serialize(Key::default(), &a.profiles, 0);
            let row = saved.lines().nth(1).unwrap();
            assert_eq!(row.split('\t').nth(3).unwrap(), index.to_string());
            let (profiles, _, _) = parse(&saved).unwrap();
            assert_eq!(profiles[0].scale, label);
            if index == 5 {
                assert_eq!(profiles[0].factor, 8);
            }
        }
    }
    #[test]
    fn shortcut_preference_restores_without_permission() {
        let root =
            std::env::temp_dir().join(format!("frost-shortcut-settings-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("frost/profiles.conf");
        let mut a = App::new();
        a.load_settings(Some(file.clone()));
        a.update(Preferred(Key::F11));
        a.update(Authorize(true));
        assert!(a.shortcut.requested);
        let mut restored = App::new();
        restored.load_settings(Some(file));
        assert_eq!(restored.shortcut.key, Key::F11);
        assert!(!restored.shortcut.requested && restored.shortcut.status.is_none());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn lifecycle() {
        let root = std::env::temp_dir().join(format!("frost-settings-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("frost/profiles.conf");
        let open = || {
            let mut a = App::new();
            a.load_settings(Some(file.clone()));
            a
        };
        let mut app = open();
        assert!(!file.exists());
        for msg in [
            Add,
            Name("Vídeo 🎬".into()),
            Program("ruta\tlocal".into()),
            Resolution(crate::Resolution::HD),
            Scale(SCALE[3]),
            Mode(MODE[1]),
            Factor(5),
            Hud(true),
            Metric(0, false),
            Source(SOURCE[1]),
            Generation(FG[0]),
        ] {
            app.update(msg)
        }
        let mut restored = open();
        assert_eq!(restored.selected, 2);
        assert_eq!(
            serialize(Key::default(), &app.profiles, 2),
            serialize(Key::default(), &restored.profiles, 2)
        );
        assert_eq!(restored.profiles[2].name, "Vídeo 🎬");
        assert_eq!(restored.profiles[2].program, "ruta\tlocal");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
        restored.update(Name("Otro".into()));
        assert_eq!(open().profiles[2].name, "Otro");
        restored.update(Confirm(true));
        restored.update(Delete);
        assert_eq!(open().profiles.len(), 2);
        assert_eq!(open().selected, 0);
        let valid = read(&file).unwrap();
        assert_eq!(parse(&valid.replacen("\t0\n", "\t500\n", 1)).unwrap().1, 0);
        for bad in [
            "invalid",
            "frost-profiles-v2\t0\n",
            "frost-profiles-v1\t1\n00\tbad",
            &valid[..valid.len() - 4],
        ] {
            fs::write(&file, bad).unwrap();
            let mut app = open();
            assert!(app.store.warning.is_some());
            app.update(Add);
            assert_eq!(read(&file).unwrap(), bad);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
