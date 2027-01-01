//! Cached HUD. Only the presentation buffer sees these pixels.
use crate::{
    diagnostics_ui, hud_layout,
    live::{CaptureHealth, Stats},
    Resolution, METRICS,
};
use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use frost_telemetry::{CpuStat, Reader};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

pub const COUNT: usize = METRICS.len();
pub const PERIOD_MS: u64 = 750;

#[derive(Default, Debug, Clone, Copy)]
pub struct System {
    ticks: Option<CpuStat>,
    cpu: Option<f64>,
    ram: Option<u64>,
    // Contextual unique AMD DRM controller metrics; not the Frost pin.
    gpu: Option<u8>,
    vram: Option<u64>,
    edge: Option<i64>,
    hotspot: Option<i64>,
    cpu_temp: Option<i64>,
}
impl System {
    pub fn read(reader: &Reader) -> Self {
        let gpu = reader
            .amd_display()
            .and_then(|bdf| reader.gpu(&bdf))
            .unwrap_or_default();
        let edge = gpu
            .temperatures
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|t| t.label.as_deref() == Some("edge"))
            .and_then(|t| t.millidegrees_c);
        let hotspot = gpu
            .temperatures
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|t| matches!(t.label.as_deref(), Some("junction" | "hotspot")))
            .and_then(|t| t.millidegrees_c);
        Self {
            ticks: reader.cpu(),
            cpu: None,
            ram: reader.memory().used,
            gpu: gpu.busy_percent,
            vram: gpu.vram_used,
            edge,
            hotspot,
            cpu_temp: cpu_temp(&reader.0),
        }
    }
    pub fn local() -> Self {
        Self::read(&Reader("/".into()))
    }
}

/// Recognized CPU package/die sensors only; absent labels remain N/D. Tdie
/// takes priority over Tctl, then package sensors (maximum if multiple).
fn cpu_temp(root: &std::path::Path) -> Option<i64> {
    use std::fs;
    fn text(path: &std::path::Path) -> Option<String> {
        Some(fs::read_to_string(path).ok()?.trim().to_owned())
    }
    let mut best: Option<(u8, i64)> = None;
    for sensor in fs::read_dir(root.join("sys/class/hwmon"))
        .ok()?
        .flatten()
        .take(64)
    {
        let path = sensor.path();
        let Some(name) = text(&path.join("name")) else {
            continue;
        };
        if !matches!(name.as_str(), "k10temp" | "coretemp" | "zenpower") {
            continue;
        }
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten().take(128) {
            let file = entry.file_name();
            let Some(label_file) = file.to_str() else {
                continue;
            };
            let Some(sensor) = label_file.strip_suffix("_label") else {
                continue;
            };
            if !sensor
                .strip_prefix("temp")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
            let Some(label) = text(&entry.path()) else {
                continue;
            };
            let rank = match (name.as_str(), label.as_str()) {
                ("k10temp" | "zenpower", "Tdie") => 3,
                ("k10temp" | "zenpower", "Tctl") => 2,
                ("coretemp", p) if p.starts_with("Package id ") => 1,
                _ => continue,
            };
            let Some(value) = text(&path.join(format!("{sensor}_input")))
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|v| (-273_150..=200_000).contains(v))
            else {
                continue;
            };
            if best.is_none_or(|(r, v)| rank > r || (rank == r && value > v)) {
                best = Some((rank, value));
            }
        }
    }
    best.map(|(_, v)| v)
}

#[derive(Default)]
pub struct Meter {
    system: System,
    sampled: bool,
    history: hud_layout::History,
    history_output: Option<Resolution>,
    availability: hud_layout::Availability,
}
impl Meter {
    pub fn new() -> Self {
        let mut meter = Self { system: System::local(), ..Self::default() };
        let metrics = meter.layout_metrics(Stats::default());
        meter.availability.observe(&metrics);
        meter
    }
    pub fn reset(&mut self) {
        // Frame measurements come from the renderer's rolling snapshot, never
        // from the UI timer. Only reset our local CPU-sampling display.
        self.sampled = false;
        self.system.cpu = None;
        self.history.clear();
        self.history_output = None;
    }
    pub fn update(&mut self, mut next: System, _now: Instant, _stats: Stats) {
        next.cpu = next
            .ticks
            .zip(self.system.ticks)
            .and_then(|(a, b)| a.busy_percent_since(b));
        self.system = next;
        self.sampled = true;
        let metrics = self.layout_metrics(Stats::default());
        self.availability.observe(&metrics);
    }
    pub fn availability(&self) -> hud_layout::Availability { self.availability }
    pub fn layout_metrics(&self, stats: Stats) -> hud_layout::Metrics {
        use hud_layout::Metrics;
        fn rate(r: frost_frame_stats::rolling::Rate) -> Option<f64> {
            r.complete
                .then_some(r.per_second)
                .flatten()
                .filter(|v| v.is_finite() && *v >= 0.)
        }
        fn ms(t: Option<std::time::Duration>) -> Option<f64> {
            Some(t?.as_secs_f64() * 1000.)
        }
        let s = self.system;
        let temp = |v: Option<i64>| v.map(|n| n as f64 / 1000.);
        let gib = |v: Option<u64>| v.map(|n| n as f64 / 1073741824.);
        let mut m = Metrics {
            cpu_percent: s.cpu,
            gpu_percent: s.gpu.map(f64::from),
            cpu_temp_c: temp(s.cpu_temp),
            gpu_temp_c: temp(s.edge),
            gpu_hotspot_c: temp(s.hotspot),
            ram_gib: gib(s.ram),
            vram_gib: gib(s.vram),
            physical_fps: None,
            ..Default::default()
        };
        if let Some(r) = stats
            .rolling
            .filter(|_| stats.health == CaptureHealth::Live)
        {
            m.source_fps = rate(r.source);
            m.real_copied_fps = rate(r.real_submitted);
            m.generated_ready_fps = rate(r.generated);
            m.generated_copied_fps = rate(r.generated_submitted);
            m.copied_fps = rate(r.submitted);
            m.copy_p50_ms = ms(r.capture_to_submit.samples.p50);
            m.copy_p95_ms = ms(r.capture_to_submit.samples.p95);
            m.gpu_p50_ms = ms(r.gpu_time.p50);
            m.frame_p50_ms = ms(r.submission_pacing.gaps.p50);
            m.frame_p95_ms = ms(r.submission_pacing.gaps.p95);
            m.drops = r.drops.complete.then(|| {
                r.drops
                    .capture
                    .saturating_add(r.drops.planner)
                    .saturating_add(r.drops.renderer)
            });
            m.backlog = r.backlog.map(|n| n as u64);
        }
        m
    }
    pub fn push_history(&mut self, stats: Stats, state: hud_layout::FrameState) {
        if let Some(output) = stats.output {
            if self.history_output != Some(output) {
                self.history.clear();
                self.history_output = Some(output);
            }
        }
        let metrics = self.layout_metrics(stats);
        self.history.push(&metrics, state);
    }
    pub fn panel(
        &self,
        res: Resolution,
        config: hud_layout::Config,
        stats: Stats,
        state: hud_layout::FrameState,
    ) -> Option<Arc<Panel>> {
        let spec = hud_layout::layout_with_availability(
            config,
            &self.layout_metrics(stats),
            &self.history,
            (res.width.into(), res.height.into()),
            state,
            self.availability(),
        )?;
        Panel::from_layout(spec)
    }
    pub fn value(&self, i: usize, s: Stats, active: bool, fg: bool) -> String {
        let system = self.system;
        let gib = |n: u64| format!("{:.2} GiB", n as f64 / 1073741824.);
        let reading = match i {
            6 if !self.sampled && system.ticks.is_some() => return "Midiendo".into(),
            6 => system.cpu.map(|v| format!("{v:.1} %")),
            7 => system.gpu.map(|v| format!("{v} %")),
            8 => system.ram.map(gib),
            9 => system.vram.map(gib),
            10 => system.edge.map(|v| format!("{:.1} °C", v as f64 / 1000.)),
            _ if !active => return "Reposo".into(),
            _ if s.health == CaptureHealth::Waiting => return "En espera".into(),
            _ if s.health != CaptureHealth::Live => return "En pausa".into(),
            3 => Some(s.skipped.to_string()), // explicitly labelled session cumulative
            5 if !fg => return "Apagado".into(),
            0 | 1 | 2 | 4 | 5 | 11 => {
                let Some(rolling) = s.rolling else {
                    return "Midiendo".into();
                };
                Some(match i {
                    0 => diagnostics_ui::rate(rolling.source),
                    1 => diagnostics_ui::rate(rolling.generated_submitted),
                    2 => diagnostics_ui::rate(rolling.submitted),
                    4 => diagnostics_ui::total_drops(rolling),
                    5 => diagnostics_ui::millis(rolling.gpu_time.p50),
                    11 => diagnostics_ui::millis(rolling.capture_to_submit.samples.p50),
                    _ => unreachable!(),
                })
            }
            _ => None,
        };
        reading.unwrap_or_else(|| "N/D".into())
    }
}

/// CPU-only synthetic example using the same rasterizer as the actual overlay.
/// The caller caches it by configuration, availability and target viewport.
pub struct Preview {
    pub rect: hud_layout::Rect,
    pub rgba: Vec<u8>,
}
pub fn preview(config: hud_layout::Config, availability: hud_layout::Availability,
               viewport: (u32,u32)) -> Option<Preview> {
    use hud_layout::{Metrics, FrameState, History, MetricId};
    // Example numbers are deliberately labeled; not hardware measurements.
    let enabled = |id, n| availability.supports(id).then_some(n);
    let sample = Metrics {
        source_fps: Some(30.), real_copied_fps: Some(30.),
        generated_ready_fps: Some(30.), generated_copied_fps: Some(30.),
        copied_fps: Some(60.), cpu_percent: Some(36.), ram_gib: Some(6.4),
        gpu_percent: enabled(MetricId::Gpu, 57.),
        vram_gib: enabled(MetricId::Vram, 1.8),
        cpu_temp_c: enabled(MetricId::CpuTemp, 53.),
        gpu_temp_c: enabled(MetricId::GpuTemp, 58.),
        gpu_hotspot_c: enabled(MetricId::GpuHotspot, 68.),
        copy_p50_ms: Some(3.2), copy_p95_ms: Some(4.5),
        gpu_p50_ms: Some(6.1), frame_p50_ms: Some(16.7),
        frame_p95_ms: Some(17.2), drops: Some(0), backlog: Some(1),
        ..Default::default()
    };
    let mut history = History::default();
    if config.preset.metrics(config.custom).graphs() {
        for i in 0..hud_layout::MAX_HISTORY {
            let wave = (i as f64 * 0.18).sin() * 2.;
            history.push(&Metrics {
                source_fps: Some(30. + wave),
                copied_fps: Some(60. + wave),
                frame_p50_ms: Some(16.7 - wave * 0.3),
                ..sample
            }, FrameState::Live);
        }
    }
    let spec = hud_layout::layout_with_availability(config, &sample, &history,
        viewport, FrameState::Live, availability)?;
    let rect = spec.rect;
    // Keep status identical to real HUD, with Ejemplo clearly outside image.
    // Avoid painting paused or fictional physical counters.
    let panel = Panel::from_layout(spec)?;
    let opacity = u16::from(panel.opacity);
    let rgba = panel.pixels.chunks_exact(4).flat_map(|p| {
        // Painter treats alpha as a binary coverage mask. Texture contains
        // straight (not premultiplied) RGBA and the same panel opacity.
        [p[2], p[1], p[0], if p[3] == 0 { 0 } else { ((255 * opacity + 50) / 100) as u8 }]
    }).collect();
    Some(Preview { rect, rgba })
}

pub type Overlay = Arc<Mutex<Option<Arc<Panel>>>>;
const LABELS: [&str; COUNT] = [
    "Fuente/s",
    "Gen. copiados/s",
    "Copias/s X11",
    "Omitidos ses.",
    "Descartes 1s",
    hud_layout::FG_GPU_TIME,
    "CPU",
    hud_layout::AMD_DRM_GPU,
    "RAM",
    hud_layout::AMD_DRM_VRAM,
    hud_layout::AMD_DRM_TEMP,
    "Copia p50",
];
pub struct Panel {
    x: usize,
    y: usize,
    opacity: u8,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}
/// A small coverage mask for one graph trace. Capsule distance approximates
/// pixel area coverage, smoothing both diagonal edges and curved joins. The
/// union (max coverage) avoids over-brightening when subsegments meet.
fn cover_segment(mask: &mut [u8], w: usize, h: usize, a: (f64, f64), b: (f64, f64), radius: f64) {
    if w == 0 || h == 0 {
        return;
    }
    let extent = radius + 0.5;
    let x0 = ((a.0.min(b.0) - extent).floor() as i32).max(0);
    let y0 = ((a.1.min(b.1) - extent).floor() as i32).max(0);
    let x1 = ((a.0.max(b.0) + extent).ceil() as i32).min(w as i32 - 1);
    let y1 = ((a.1.max(b.1) + extent).ceil() as i32).min(h as i32 - 1);
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len2 = dx * dx + dy * dy;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let vx = x as f64 - a.0;
            let vy = y as f64 - a.1;
            let t = if len2 > 0. {
                ((vx * dx + vy * dy) / len2).clamp(0., 1.)
            } else {
                0.
            };
            let distance = (vx - t * dx).hypot(vy - t * dy);
            let coverage = ((extent - distance).clamp(0., 1.) * 255.).round() as u8;
            let i = y as usize * w + x as usize;
            mask[i] = mask[i].max(coverage);
        }
    }
}
fn trace_coverage(trace: &hud_layout::Trace, plot: hud_layout::Rect, radius: f64) -> Vec<u8> {
    let w = plot.width as usize;
    let h = plot.height as usize;
    let Some(count) = w.checked_mul(h) else {
        return Vec::new();
    };
    if count > 2_000_000 {
        return Vec::new();
    }
    let mut mask = vec![0; count];
    let local = |(x, y): (f64, f64)| (x - plot.x as f64, y - plot.y as f64);
    for span in &trace.segments {
        // At most 128 subdivisions per adjacent history pair, not per
        // display pixel or full frame. Short segments cost only 2-4 samples.
        let steps = ((span.to.0 - span.from.0).abs() + (span.to.1 - span.from.1).abs())
            .ceil()
            .clamp(2., 128.) as usize;
        let mut a = local(span.from);
        for j in 1..=steps {
            let b = local(span.point(j as f64 / steps as f64));
            cover_segment(&mut mask, w, h, a, b, radius);
            a = b;
        }
    }
    for &point in &trace.dots {
        let p = local(point);
        cover_segment(&mut mask, w, h, p, p, radius);
    }
    mask
}

impl Panel {
    pub fn build(
        res: Resolution,
        selected: &[bool; COUNT],
        value: impl Fn(usize) -> String,
    ) -> Option<Arc<Self>> {
        let fields: Vec<_> = selected
            .iter()
            .enumerate()
            .filter(|(_, show)| **show)
            .map(|(i, _)| (LABELS[i], value(i)))
            .collect();
        if fields.is_empty() {
            return None;
        }
        let scale = if res == Resolution::SD { 1.0 } else { 1.25 };
        let font = FontRef::try_from_slice(iced_graphics::text::FIRA_SANS_REGULAR)
            .expect("Fira Sans integrada");
        let cols = fields.len().min(2);
        let cell = (178. * scale) as usize;
        let line = (21. * scale) as usize;
        let width = cols * cell + 12;
        let height = fields.len().div_ceil(cols) * line + 12;
        let mut panel = Self {
            x: 8,
            y: 8,
            opacity: 100,
            width,
            height,
            pixels: [32, 23, 16, 255].repeat(width * height),
        };
        for y in 0..height {
            for x in 0..width {
                let color = if x < 3 {
                    [244, 225, 135]
                } else if y > 5 && (y - 6) / line % 2 == 1 && y < height - 6 {
                    [45, 33, 23]
                } else {
                    continue;
                };
                let index = (y * width + x) * 4;
                panel.pixels[index..index + 3].copy_from_slice(&color);
            }
        }
        for (i, (label, text)) in fields.iter().enumerate() {
            let x = (i % cols) * cell + 12;
            let y = (i / cols) * line + 6;
            panel.text(&font, label, (x, y), (cell / 2, line), false, scale);
            panel.text(
                &font,
                text,
                (x + cell / 2, y),
                (cell / 2 - 9, line),
                true,
                scale,
            );
        }
        Some(Arc::new(panel))
    }
    fn from_layout(spec: hud_layout::RenderSpec) -> Option<Arc<Self>> {
        use hud_layout::{CellStyle, Color, MetricId};
        let rect = spec.rect;
        let width = rect.width as usize;
        let height = rect.height as usize;
        let count = width.checked_mul(height)?;
        if count == 0 || count > 2_000_000 {
            return None;
        }
        let bg = spec.background;
        let mut p = Self {
            x: rect.x as usize,
            y: rect.y as usize,
            opacity: spec.opacity_percent,
            width,
            height,
            pixels: [bg.2, bg.1, bg.0, 255].repeat(count),
        };
        let font = FontRef::try_from_slice(iced_graphics::text::FIRA_SANS_REGULAR).ok()?;
        let unit = spec.font_px as f32 / 17.;
        let px = |n: f32| (n * unit).round().max(1.) as usize;
        let label_size = (14. * unit).max(8.);
        let val_size = 17. * unit;
        let pad = px(10.);
        let radius = px(11.).min(width / 2).min(height / 2);
        // Pixel mask on rounded corners; preserve game pixels outside Frost.
        for y in 0..height {
            for x in 0..width {
                let dx = if x < radius {
                    radius - x - 1
                } else if x >= width - radius {
                    x - (width - radius)
                } else {
                    0
                };
                let dy = if y < radius {
                    radius - y - 1
                } else if y >= height - radius {
                    y - (height - radius)
                } else {
                    0
                };
                if dx * dx + dy * dy >= radius * radius {
                    p.pixels[(y * width + x) * 4 + 3] = 0;
                }
            }
        }
        // Colour only the brand and live/paused status, not every label.
        p.line(
            (pad as i32, px(17.) as i32),
            ((pad + px(3.)) as i32, px(17.) as i32),
            Color(111, 211, 227),
        );
        p.draw_text(
            &font,
            "FROST",
            (pad + px(8.), pad - px(3.)),
            (width / 2, px(19.)),
            14. * unit,
            Color(111, 211, 227),
            false,
        );
        p.draw_text(
            &font,
            spec.status,
            (width / 2, pad - px(3.)),
            (width / 2 - pad, px(19.)),
            label_size,
            spec.label_color,
            true,
        );
        for cell in &spec.cells {
            let x = (cell.rect.x - rect.x) as usize;
            let y = (cell.rect.y - rect.y) as usize;
            let w = cell.rect.width as usize;
            let h = cell.rect.height as usize;
            let gap = px(8.).min(w / 4);
            let ink = if cell.value == "N/D"
                || (!matches!(spec.status, "Activo") && cell.value == spec.status)
            {
                spec.label_color
            } else {
                cell.color
            };
            match cell.style {
                CellStyle::Hero => {
                    // Lead with delivered X11 copies, explicitly identified.
                    p.draw_text(
                        &font,
                        "TOTAL X11 / s",
                        (x, y + px(3.)),
                        (w - gap, px(19.)),
                        label_size,
                        spec.label_color,
                        false,
                    );
                    p.draw_text(
                        &font,
                        &cell.value,
                        (x, y + px(19.)),
                        (w - gap, h.saturating_sub(px(21.))),
                        36. * unit,
                        ink,
                        false,
                    );
                }
                CellStyle::Compact => {
                    let (label, value_size) = if cell.metric == MetricId::Physical {
                        ("FPS físicos", 19. * unit)
                    } else {
                        (cell.label, 19. * unit)
                    };
                    let offset = if cell.metric == MetricId::Physical {
                        px(5.)
                    } else {
                        0
                    };
                    p.draw_text(
                        &font,
                        label,
                        (x + gap / 2, y + offset),
                        (w - gap, px(18.)),
                        label_size,
                        spec.label_color,
                        false,
                    );
                    p.draw_text(
                        &font,
                        &cell.value,
                        (x + gap / 2, y + px(18.) + offset),
                        (w - gap, px(24.).min(h.saturating_sub(px(18.) + offset))),
                        value_size,
                        ink,
                        false,
                    );
                }
                CellStyle::Gauge | CellStyle::Inline => {
                    let actual_gauge = cell.style == CellStyle::Gauge && cell.fraction.is_some();
                    let line_h = if actual_gauge {
                        h.saturating_sub(px(8.))
                    } else {
                        h
                    };
                    let value_w = w * 2 / 5;
                    p.draw_text(
                        &font,
                        cell.label,
                        (x + gap / 2, y),
                        (w - value_w - gap, line_h),
                        label_size,
                        spec.label_color,
                        false,
                    );
                    p.draw_text(
                        &font,
                        &cell.value,
                        (x + w - value_w - gap / 2, y),
                        (value_w, line_h),
                        val_size,
                        ink,
                        true,
                    );
                    if let Some(frac) = cell.fraction {
                        let left = x + gap / 2;
                        let right = x + w - gap / 2;
                        let filled = (right - left) * usize::from(frac) / 10000;
                        for t in 0..px(3.) {
                            let yy = y + h - px(5.) + t;
                            p.line(
                                (left as i32, yy as i32),
                                ((right - 1) as i32, yy as i32),
                                Color(52, 65, 81),
                            );
                            if filled > 0 {
                                p.line(
                                    (left as i32, yy as i32),
                                    ((left + filled - 1) as i32, yy as i32),
                                    cell.color,
                                );
                            }
                        }
                    }
                }
            }
        }
        for graph in &spec.graphs {
            let x = (graph.rect.x - rect.x) as usize;
            let y = (graph.rect.y - rect.y) as usize;
            let w = graph.rect.width as usize;
            let top = (graph.plot.y - graph.rect.y) as usize;
            // Names follow the same order as the trace colours; the interval
            // graph carries units/range separately. No traces are synthesized.
            if graph.traces.len() == 3 && w >= 120 {
                let names = ["Capt.", "Gen.", "X11"];
                let colors = [
                    graph.traces[0].color,
                    graph.traces[1].color,
                    graph.traces[2].color,
                ];
                let each = (w * 2 / 3) / 3;
                for i in 0..3 {
                    p.draw_text(
                        &font,
                        names[i],
                        (x + i * each, y),
                        (each.saturating_sub(2), top),
                        label_size,
                        colors[i],
                        false,
                    );
                }
            } else {
                p.draw_text(
                    &font,
                    graph.label,
                    (x, y),
                    (w * 2 / 3, top),
                    label_size,
                    spec.label_color,
                    false,
                );
            }
            p.draw_text(
                &font,
                &graph.legend,
                (x + w * 2 / 3, y),
                (w / 3, top),
                label_size,
                spec.label_color,
                true,
            );
            let gx = (graph.plot.x - rect.x) as i32;
            let gy = (graph.plot.y - rect.y) as i32;
            let right = gx + graph.plot.width as i32 - 1;
            let bottom = gy + graph.plot.height as i32 - 1;
            p.line((gx, bottom), (right, bottom), Color(48, 65, 82));
            for trace in &graph.traces {
                let w = graph.plot.width as usize;
                let h = graph.plot.height as usize;
                let mask = trace_coverage(trace, graph.plot, (0.85 * unit as f64).clamp(0.75, 1.8));
                for (j, a) in mask.into_iter().enumerate() {
                    if a == 0 {
                        continue;
                    }
                    let x = gx as usize + j % w;
                    let y = gy as usize + j / w;
                    if j / w >= h || x >= p.width || y >= p.height {
                        continue;
                    }
                    let at = (y * p.width + x) * 4;
                    let alpha = a as u16;
                    for (dst, src) in p.pixels[at..at + 3].iter_mut().zip([
                        trace.color.2,
                        trace.color.1,
                        trace.color.0,
                    ]) {
                        *dst =
                            ((*dst as u16 * (255 - alpha) + src as u16 * alpha + 127) / 255) as u8;
                    }
                }
            }
        }
        Some(Arc::new(p))
    }
    fn line(&mut self, (mut x, mut y): (i32, i32), (x2, y2): (i32, i32), color: hud_layout::Color) {
        let dx = (x2 - x).abs();
        let sx = if x < x2 { 1 } else { -1 };
        let dy = -(y2 - y).abs();
        let sy = if y < y2 { 1 } else { -1 };
        let mut err = dx + dy;
        // Bounded geometry from RenderSpec. Every point is clipped regardless.
        for _ in 0..=(dx.max(-dy) + 1) {
            if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
                let i = (y as usize * self.width + x as usize) * 4;
                self.pixels[i..i + 3].copy_from_slice(&[color.2, color.1, color.0]);
            }
            if x == x2 && y == y2 {
                break;
            }
            let e = 2 * err;
            if e >= dy {
                err += dy;
                x += sx;
            }
            if e <= dx {
                err += dx;
                y += sy;
            }
        }
    }
    fn draw_text(
        &mut self,
        font: &FontRef<'_>,
        text: &str,
        (x, y): (usize, usize),
        (width, height): (usize, usize),
        size: f32,
        color: hud_layout::Color,
        right: bool,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let size = size.min(height as f32);
        let scaled = font.as_scaled(PxScale::from(size));
        let length: f32 = text
            .chars()
            .map(|ch| scaled.h_advance(scaled.glyph_id(ch)))
            .sum();
        let factor = (width as f32 / length.max(1.)).min(1.);
        let scaled = font.as_scaled(PxScale {
            x: size * factor,
            y: size,
        });
        let mut pen = if right {
            (x + width) as f32 - length * factor
        } else {
            x as f32
        };
        let baseline = (y as f32 + (height as f32 - size) / 2. + scaled.ascent()).round();
        let ink = [color.2 as f32, color.1 as f32, color.0 as f32];
        for ch in text.chars() {
            let mut glyph = scaled.scaled_glyph(ch);
            glyph.position = point(pen, baseline);
            pen += scaled.h_advance(glyph.id);
            if let Some(outline) = scaled.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|dx, dy, a| {
                    let px = bounds.min.x as i32 + dx as i32;
                    let py = bounds.min.y as i32 + dy as i32;
                    if px < 0 || py < 0 {
                        return;
                    }
                    let (px, py) = (px as usize, py as usize);
                    if px < x
                        || py < y
                        || px >= x.saturating_add(width)
                        || py >= y.saturating_add(height)
                        || px >= self.width
                        || py >= self.height
                    {
                        return;
                    }
                    let index = (py * self.width + px) * 4;
                    for (dst, src) in self.pixels[index..index + 3].iter_mut().zip(ink) {
                        *dst = (*dst as f32 * (1. - a) + src * a).round() as u8;
                    }
                });
            }
        }
    }
    fn text(
        &mut self,
        font: &FontRef<'_>,
        text: &str,
        (x, y): (usize, usize),
        (width, line): (usize, usize),
        right: bool,
        scale: f32,
    ) {
        let size = 15.5 * scale;
        let scaled = font.as_scaled(PxScale::from(size));
        let length: f32 = text
            .chars()
            .map(|ch| scaled.h_advance(scaled.glyph_id(ch)))
            .sum();
        let factor = (width as f32 / length.max(1.)).min(1.);
        let scaled = font.as_scaled(PxScale {
            x: size * factor,
            y: size,
        });
        let mut pen = if right {
            (x + width) as f32 - length * factor
        } else {
            x as f32
        };
        let baseline = (y as f32 + (line as f32 - size) / 2. + scaled.ascent()).round();
        let ink = if right {
            [250., 239., 170.]
        } else {
            [231., 221., 210.]
        };
        for ch in text.chars() {
            let mut glyph = scaled.scaled_glyph(ch);
            glyph.position = point(pen, baseline);
            pen += scaled.h_advance(glyph.id);
            if let Some(outline) = scaled.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|dx, dy, a| {
                    let px = (bounds.min.x as i32 + dx as i32) as usize;
                    let py = (bounds.min.y as i32 + dy as i32) as usize;
                    if px >= self.width || py >= self.height {
                        return;
                    }
                    let index = (py * self.width + px) * 4;
                    for (dst, src) in self.pixels[index..index + 3].iter_mut().zip(ink) {
                        *dst = (*dst as f32 * (1. - a) + src * a).round() as u8;
                    }
                });
            }
        }
    }
    /// Half-open client coordinates of the raster that paint can touch.
    /// Includes rounded corners (masked pixels stay unchanged). O(1), no scan.
    /// A panel built for a larger surface is skipped, never partially clipped.
    pub(crate) fn paint_bounds(&self, res: Resolution) -> Option<hud_layout::Rect> {
        if !(1..=100).contains(&self.opacity)
            || self.width == 0
            || self.height == 0
            || self.x.checked_add(self.width)? > usize::from(res.width)
            || self.y.checked_add(self.height)? > usize::from(res.height)
            || self.width.checked_mul(self.height)?.checked_mul(4)? != self.pixels.len()
        {
            return None;
        }
        // Every coordinate now fits the u16 client extent, including both ends.
        Some(hud_layout::Rect {
            x: self.x as u32,
            y: self.y as u32,
            width: self.width as u32,
            height: self.height as u32,
        })
    }

    /// Inactive standalone HUD raster prototype. Produces only a panel-sized
    /// little-endian premultiplied ARGB/BGRA buffer, not source/game pixels.
    /// A future compositor-specific presenter must independently prove an
    /// ARGB visual, alpha composition, stacking and empty input region.
    /// No current production caller is allowed to map a new window with it.
    #[allow(dead_code)]
    pub(crate) fn standalone_argb(&self, res: Resolution) -> Option<(hud_layout::Rect, Vec<u8>)> {
        let rect = self.paint_bounds(res)?;
        // Bound standalone allocations to 2 million pixels (8 MB); reject
        // without silently cropping the user-selected HUD or screen.
        if self.width.checked_mul(self.height)? > 2_000_000 { return None; }
        let mut bgra = Vec::with_capacity(self.pixels.len());
        for p in self.pixels.chunks_exact(4) {
            let a = (u16::from(p[3]) * u16::from(self.opacity) + 50) / 100;
            for &channel in &p[..3] {
                bgra.push(((u16::from(channel) * a + 127) / 255) as u8);
            }
            bgra.push(a as u8);
        }
        Some((rect, bgra))
    }

    pub fn paint(&self, res: Resolution, bgrx: &mut [u8]) {
        let Some(rect) = self.paint_bounds(res) else {
            return;
        };
        let stride = usize::from(res.width) * 4;
        if stride.checked_mul(usize::from(res.height)) != Some(bgrx.len()) {
            return;
        }
        let row_bytes = rect.width as usize * 4;
        let opacity = u16::from(self.opacity);
        for (y, row) in self.pixels.chunks_exact(row_bytes).enumerate() {
            let at = (y + rect.y as usize) * stride + rect.x as usize * 4;
            let dst = &mut bgrx[at..at + row_bytes];
            for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                if s[3] == 0 {
                    continue;
                }
                if opacity == 100 {
                    d[..3].copy_from_slice(&s[..3]);
                } else {
                    for i in 0..3 {
                        d[i] = ((d[i] as u16 * (100 - opacity) + s[i] as u16 * opacity + 50) / 100)
                            as u8;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_argb_is_panel_only_premultiplied_and_bounded() {
        let panel = Panel { x: 8, y: 8, opacity: 50, width: 3, height: 1,
            pixels: vec![80,160,240,255, 255,128,64,0, 100,200,40,128] };
        let (rect, bgra) = panel.standalone_argb(Resolution::SD).unwrap();
        assert_eq!((rect.x,rect.y,rect.width,rect.height),(8,8,3,1));
        assert_eq!(bgra, [40,80,120,128,0,0,0,0,25,50,10,64]);
        assert!(panel.standalone_argb(Resolution { width:10,height:9 }).is_none());
        assert_eq!(panel.pixels[0..4], [80,160,240,255]);
    }

    #[test]
    fn preview_is_bounded_rgba_and_uses_panel_opacity() {
        use hud_layout::{Config, Availability, Position};
        for position in Position::ALL {
            let p = preview(Config { position, opacity_percent: 100, ..Default::default() },
                Availability::default(), (640,360)).unwrap();
            assert!(p.rect.x+p.rect.width <= 640 && p.rect.y+p.rect.height <= 360);
            assert_eq!(p.rgba.len(), (p.rect.width*p.rect.height*4) as usize);
            assert!(p.rgba.chunks_exact(4).any(|p| p[3] == 0));
            assert!(p.rgba.chunks_exact(4).any(|p| p[3] == 255));
        }
        let p = preview(Config { opacity_percent: 82, ..Default::default() },
            Availability::default(), (640,360)).unwrap();
        assert!(p.rgba.chunks_exact(4).all(|p| p[3] == 0 || p[3] == 209));
    }
    #[test]
    fn idle_missing_zero_and_paused() {
        use frost_frame_stats::rolling::{Percentiles, Rate, Snapshot};
        use std::time::Duration;
        let mut meter = Meter::default();
        let mut stats = Stats::default();
        assert_eq!(meter.value(0, stats, false, true), "Reposo");
        assert_eq!(meter.value(7, stats, false, true), "N/D");
        let now = Instant::now();
        stats.source = 9999; // old cumulative values are not rolling rates
        stats.generated = 1234;
        stats.presented = 4567;
        stats.health = CaptureHealth::Live;
        assert_eq!(meter.value(0, stats, true, true), "Midiendo");
        let mut sys = System {
            gpu: Some(0),
            ..Default::default()
        };
        sys.ticks = frost_telemetry::parse_cpu_stat("cpu 10 0 0 90");
        meter.update(sys, now, stats);
        sys.ticks = frost_telemetry::parse_cpu_stat("cpu 30 0 0 170");
        meter.update(sys, now + Duration::from_secs(1), stats);
        assert_eq!(meter.value(6, stats, true, true), "20.0 %");
        assert_eq!(meter.value(7, stats, true, true), "0 %");
        let rate = |n| Rate {
            count: n,
            complete: true,
            per_second: Some(n as f64),
        };
        stats.rolling = Some(Snapshot {
            span: Duration::from_secs(1),
            source: rate(30),
            generated: rate(29),
            generated_submitted: rate(20),
            submitted: rate(49),
            gpu_time: Percentiles {
                p50: Some(Duration::from_micros(4500)),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(meter.value(0, stats, true, true), "30.0");
        assert_eq!(meter.value(1, stats, true, true), "20.0");
        assert_eq!(meter.value(2, stats, true, true), "49.0");
        assert_eq!(meter.value(5, stats, true, true), "4.5 ms");
        stats.rolling.as_mut().unwrap().source = rate(0);
        assert_eq!(meter.value(0, stats, true, true), "0.0");
        stats.rolling.as_mut().unwrap().generated_submitted = rate(0);
        assert_eq!(meter.layout_metrics(stats).generated_copied_fps, Some(0.));
        stats.health = CaptureHealth::UnchangedPassthrough;
        assert_eq!(meter.value(0, stats, true, true), "En pausa");
        assert_eq!(meter.value(7, stats, true, true), "0 %");
    }
    #[test]
    fn only_selected_fields_are_painted() {
        for res in [Resolution::SD, Resolution::HD] {
            let mut mask = [false; COUNT];
            assert!(Panel::build(res, &mask, |_| panic!()).is_none());
            mask[7] = true;
            let one = Panel::build(res, &mask, |i| {
                assert_eq!(i, 7);
                "0 %".into()
            })
            .unwrap();
            let all = Panel::build(res, &[true; COUNT], |_| "12.5".into()).unwrap();
            assert!(one.width < all.width && one.height < all.height);
            let mut pixels = vec![0; 4 * res.pixels()];
            all.paint(res, &mut pixels);
            assert!(pixels.iter().filter(|&&b| b > 150).count() > 500);
            assert!(pixels[(res.height as usize - 1) * res.width as usize * 4..]
                .iter()
                .all(|v| *v == 0));
        }
    }
    #[test]
    fn paint_bounds_match_edges_mask_opacity_and_invalid_geometry() {
        let res = Resolution {
            width: 5,
            height: 3,
        };
        let mut panel = Panel {
            x: 3,
            y: 2,
            width: 2,
            height: 1,
            opacity: 50,
            pixels: vec![255, 255, 255, 0, 100, 200, 150, 255],
        };
        let base = [20, 40, 60, 211].repeat(res.pixels());
        let mut dst = base.clone();
        assert_eq!(
            panel.paint_bounds(res),
            Some(hud_layout::Rect {
                x: 3,
                y: 2,
                width: 2,
                height: 1
            })
        );
        panel.paint(res, &mut dst);
        assert_eq!(&dst[..56], &base[..56]);
        assert_eq!(&dst[56..], &[60, 120, 105, 211]);
        let mut short = base[..59].to_vec();
        panel.paint(res, &mut short);
        assert_eq!(short.as_slice(), &base[..59]);
        for (x, y, opacity) in [
            (3, 2, 0),
            (4, 2, 100),
            (3, 3, 100),
            (usize::MAX, 0, 1),
            (0, usize::MAX, 1),
        ] {
            panel.x = x;
            panel.y = y;
            panel.opacity = opacity;
            assert_eq!(panel.paint_bounds(res), None);
            dst.copy_from_slice(&base);
            panel.paint(res, &mut dst);
            assert_eq!(dst, base);
        }
        panel.x = 0;
        panel.y = 0;
        panel.pixels.pop();
        assert!(panel.paint_bounds(res).is_none());
    }

    #[test]
    fn compact_restore_matches_clean_composition_including_antialiased_curves() {
        use hud_layout::{Config, FrameState, History, Metrics, Position, Preset, Rect};
        let res = Resolution::SD;
        let mut history = History::default();
        for i in 0..120 {
            let metrics = Metrics {
                source_fps: Some(40. + 12. * (i as f64 * 0.19).sin()),
                ..Default::default()
            };
            history.push(
                &metrics,
                if (38..49).contains(&i) {
                    FrameState::Paused
                } else {
                    FrameState::Live
                },
            );
        }
        let make = |preset, position, opacity_percent| {
            let spec = hud_layout::layout(
                Config {
                    preset,
                    position,
                    opacity_percent,
                    ..Default::default()
                },
                &Metrics {
                    source_fps: Some(40.),
                    ..Default::default()
                },
                &history,
                (res.width.into(), res.height.into()),
                FrameState::Live,
            )?;
            if preset == Preset::Graphs {
                let graph = &spec.graphs[0];
                assert!(trace_coverage(&graph.traces[0], graph.plot, 0.85)
                    .iter()
                    .any(|&a| a > 0 && a < 255));
            }
            Panel::from_layout(spec)
        };
        let states = [
            make(Preset::Graphs, Position::TopLeft, 100),
            make(Preset::Graphs, Position::TopLeft, 1),
            make(Preset::Graphs, Position::TopCenter, 50),
            make(Preset::Fps, Position::BottomRight, 99),
            make(Preset::Fps, Position::TopLeft, 100),
            make(Preset::Graphs, Position::TopLeft, 0),
            make(Preset::Off, Position::TopLeft, 100),
        ];
        assert!(states[..5].iter().all(Option::is_some));
        assert!(states[5..].iter().all(Option::is_none));
        let base: Vec<u8> = (0..4 * res.pixels()).map(|i| (i % 251) as u8).collect();
        let stride = usize::from(res.width) * 4;
        let rows = |r: Rect| {
            (r.y..r.y + r.height).map(move |y| {
                let at = y as usize * stride + r.x as usize * 4;
                at..at + r.width as usize * 4
            })
        };
        // Full images below are test oracles only. The simulated cache stores
        // just one compact background; no pixel diff determines its bounds.
        let mut dst = base.clone();
        let mut oracle = base.clone();
        let mut saved = Vec::new();
        let mut old: Option<Rect> = None;
        for next in states.iter().cycle().take(105) {
            if let Some(a) = old.take() {
                for (range, clean) in rows(a).zip(saved.chunks_exact(a.width as usize * 4)) {
                    dst[range].copy_from_slice(clean);
                }
            }
            assert!(dst == base, "residue after restoring the old bounds");
            saved.clear();
            oracle.copy_from_slice(&base);
            if let Some(panel) = next {
                let b = panel.paint_bounds(res).unwrap();
                for range in rows(b) {
                    saved.extend_from_slice(&dst[range]);
                }
                assert_eq!(saved.len(), 4 * b.width as usize * b.height as usize);
                panel.paint(res, &mut dst);
                panel.paint(res, &mut oracle);
                assert!(dst != base, "expected a visible panel");
                old = Some(b);
            }
            assert!(dst == oracle, "compact restore diverged from a clean frame");
        }
    }

    #[test]
    fn raster_has_partial_coverage_preserves_gaps_and_singletons() {
        use hud_layout::{Config, FrameState, History, Metrics, Preset};
        let mut history = History::default();
        for i in 0..120 {
            let m = Metrics {
                source_fps: Some(20. + (i as f64 * 0.21).sin() * 13.),
                ..Default::default()
            };
            let state = if (30..45).contains(&i) || (46..65).contains(&i) {
                FrameState::Paused
            } else {
                FrameState::Live
            };
            history.push(&m, state);
        }
        let m = Metrics {
            source_fps: Some(20.),
            ..Default::default()
        };
        let spec = hud_layout::layout(
            Config {
                preset: Preset::Graphs,
                ..Default::default()
            },
            &m,
            &history,
            (640, 360),
            FrameState::Live,
        )
        .unwrap();
        let g = &spec.graphs[0];
        let trace = &g.traces[0];
        let mask = trace_coverage(trace, g.plot, 0.85);
        let w = g.plot.width as usize;
        assert!(mask.iter().any(|&v| v > 0 && v < 255));
        assert!(mask.iter().any(|&v| v == 255));
        assert_eq!(trace.dots.len(), 1);
        for sample in [37, 55] {
            let x = (sample as f64 * (w - 1) as f64 / 119.).round() as usize;
            assert!(mask.chunks_exact(w).all(|row| row[x] == 0));
        }
        let dot = (trace.dots[0].0 - g.plot.x as f64).round() as usize;
        assert!(mask.chunks_exact(w).any(|row| row[dot] > 0));
        assert_eq!(mask.len(), w * g.plot.height as usize);
    }
    #[test]
    fn actual_painter_all_presets_and_positions() {
        use hud_layout::{Config, FrameState, History, MetricMask, Metrics, Position, Preset};
        let m = Metrics {
            source_fps: Some(40.),
            real_copied_fps: Some(39.),
            generated_ready_fps: Some(38.),
            generated_copied_fps: Some(34.),
            copied_fps: Some(73.),
            physical_fps: None,
            cpu_percent: Some(42.),
            gpu_percent: Some(94.),
            cpu_temp_c: Some(58.),
            gpu_temp_c: Some(71.),
            gpu_hotspot_c: Some(88.),
            ram_gib: Some(11.6),
            vram_gib: Some(5.2),
            copy_p50_ms: Some(18.),
            copy_p95_ms: Some(30.),
            gpu_p50_ms: Some(5.),
            frame_p50_ms: Some(13.7),
            frame_p95_ms: Some(16.8),
            drops: Some(4),
            backlog: Some(1),
            ..Default::default()
        };
        let mut hist = History::default();
        for i in 0..120 {
            let mut data = m;
            let t = i as f64;
            data.source_fps = Some(40. + 5. * (t * 0.09).sin() + 2. * (t * 0.25).cos());
            data.generated_copied_fps = Some(34. + 8. * (t * 0.082).sin());
            data.copied_fps = Some(74. + 11. * (t * 0.086).sin() + 3. * (t * 0.19).cos());
            data.frame_p50_ms = Some(13.7 + 2.2 * (t * 0.17).sin() + 0.8 * (t * 0.41).cos());
            hist.push(
                &data,
                if (47..54).contains(&i) {
                    FrameState::Paused
                } else {
                    FrameState::Live
                },
            );
        }
        for res in [
            Resolution::SD,
            Resolution {
                width: 2560,
                height: 1440,
            },
        ] {
            for preset in Preset::ALL {
                for position in Position::ALL {
                    let config = Config {
                        preset,
                        position,
                        scale_percent: 100,
                        opacity_percent: 82,
                        custom: MetricMask((1 << 20) - 1),
                    };
                    let spec = hud_layout::layout(
                        config,
                        &m,
                        &hist,
                        (res.width.into(), res.height.into()),
                        FrameState::Live,
                    );
                    if preset == Preset::Off {
                        assert!(spec.is_none());
                        continue;
                    }
                    let spec = spec.expect("preset visible");
                    let panel = Panel::from_layout(spec).expect("paintable spec");
                    let mut pixels = [40, 50, 60, 0].repeat(res.pixels());
                    panel.paint(res, &mut pixels);
                    let stride = res.width as usize;
                    let sample = |x: usize, y: usize| {
                        &pixels[(y * stride + x) * 4..(y * stride + x) * 4 + 3]
                    };
                    assert_ne!(
                        sample(panel.x + panel.width / 2, panel.y + panel.height / 2),
                        [40, 50, 60]
                    );
                    assert_eq!(
                        sample(
                            if panel.x > 0 {
                                panel.x - 1
                            } else {
                                panel.x + panel.width
                            },
                            panel.y
                        ),
                        [40, 50, 60]
                    );
                    if position == Position::TopLeft {
                        if let Some(dir) = std::env::var_os("FROST_HUD_FIXTURES") {
                            // Explicit opt-in; fixture display data is synthetic and clearly labelled by output name.
                            let mut ppm =
                                format!("P6\n{} {}\n255\n", res.width, res.height).into_bytes();
                            ppm.extend(pixels.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]));
                            std::fs::write(
                                std::path::Path::new(&dir)
                                    .join(format!("{preset:?}-{}.ppm", res.height)),
                                ppm,
                            )
                            .unwrap();
                        }
                    }
                }
            }
        }
    }
    #[test]
    #[ignore = "lecturas locales de solo lectura"]
    fn local_sample() {
        let mut meter = Meter::new();
        std::thread::sleep(std::time::Duration::from_millis(PERIOD_MS));
        meter.update(System::local(), Instant::now(), Stats::default());
        println!("{:?}", meter.system);
        assert!(meter.system.cpu.is_some() && meter.system.ram.is_some());
    }
}
