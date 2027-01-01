//! Independent, original Frost HUD layout. Only the overlay's own renderer
//! consumes this specification. No sampling, GPU work, or external assets.
//! Reference for the *idea* of compact/horizontal/preset HUDs:
//! https://github.com/flightlessmango/MangoHud (no code or assets used).
use std::collections::VecDeque;

/// Hardware metrics currently come from the unique AMD controller found
/// through DRM. They are NOT measurements of the selected Frost GPU.
pub const AMD_DRM_SCOPE_NOTE: &str =
    "GPU, VRAM y temperaturas AMD DRM: controladora AMD única detectada por DRM, no necesariamente la GPU elegida ni la que presenta. N/D sin lectura.";
pub const AMD_DRM_GPU: &str = "GPU AMD DRM";
pub const AMD_DRM_VRAM: &str = "VRAM AMD DRM";
pub const AMD_DRM_TEMP: &str = "Edge AMD DRM";
pub const AMD_DRM_HOTSPOT: &str = "Hotspot AMD DRM";
pub const FG_GPU_TIME: &str = "FG Vulkan p50";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preset {
    Off,
    #[default]
    Fps,
    Hardware,
    Temps,
    Graphs,
    Extended,
    Custom,
}
impl Preset {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Fps,
        Self::Hardware,
        Self::Temps,
        Self::Graphs,
        Self::Extended,
        Self::Custom,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Oculto",
            Self::Fps => "Solo FPS",
            Self::Hardware => "Rendimiento",
            Self::Temps => "Rendimiento + temperaturas",
            Self::Graphs => "Con gráficas",
            Self::Extended => "Completo",
            Self::Custom => "Personalizado",
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Position {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}
impl Position {
    pub const ALL: [Self; 6] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Arriba izquierda",
            Self::TopCenter => "Arriba centro",
            Self::TopRight => "Arriba derecha",
            Self::BottomLeft => "Abajo izquierda",
            Self::BottomCenter => "Abajo centro",
            Self::BottomRight => "Abajo derecha",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MetricId {
    Source,
    RealCopied,
    GeneratedReady,
    GeneratedCopied,
    TotalCopied,
    Physical,
    Cpu,
    Gpu,
    CpuTemp,
    GpuTemp,
    GpuHotspot,
    Ram,
    Vram,
    CopyP50,
    CopyP95,
    GpuP50,
    FrameP50,
    FrameP95,
    Drops,
    Backlog,
}
impl MetricId {
    pub const ALL: [Self; 20] = [
        Self::Source,
        Self::RealCopied,
        Self::GeneratedReady,
        Self::GeneratedCopied,
        Self::TotalCopied,
        Self::Physical,
        Self::Cpu,
        Self::Gpu,
        Self::CpuTemp,
        Self::GpuTemp,
        Self::GpuHotspot,
        Self::Ram,
        Self::Vram,
        Self::CopyP50,
        Self::CopyP95,
        Self::GpuP50,
        Self::FrameP50,
        Self::FrameP95,
        Self::Drops,
        Self::Backlog,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "Fuente capt./s",
            Self::RealCopied => "Orig. X11/s",
            Self::GeneratedReady => "Gen. listos/s",
            Self::GeneratedCopied => "Gen. X11/s",
            Self::TotalCopied => "Total X11/s",
            Self::Physical => "FPS físicos",
            Self::Cpu => "CPU",
            Self::Gpu => AMD_DRM_GPU,
            Self::CpuTemp => "CPU °C",
            Self::GpuTemp => AMD_DRM_TEMP,
            Self::GpuHotspot => AMD_DRM_HOTSPOT,
            Self::Ram => "RAM",
            Self::Vram => AMD_DRM_VRAM,
            Self::CopyP50 => "Copia p50",
            Self::CopyP95 => "Copia p95",
            Self::GpuP50 => FG_GPU_TIME,
            Self::FrameP50 => "Intervalo p50",
            Self::FrameP95 => "Intervalo p95",
            Self::Drops => "Descartes 1s",
            Self::Backlog => "Cola",
        }
    }
    fn hardware(self) -> bool {
        matches!(
            self,
            Self::Cpu
                | Self::Gpu
                | Self::CpuTemp
                | Self::GpuTemp
                | Self::GpuHotspot
                | Self::Ram
                | Self::Vram
        )
    }
    fn color(self) -> Color {
        match self {
            Self::Source | Self::RealCopied => Color(231, 235, 243),
            Self::GeneratedReady | Self::GeneratedCopied => Color(111, 211, 227),
            Self::TotalCopied => Color(155, 232, 179),
            Self::Physical => Color(191, 199, 215),
            Self::Cpu | Self::CpuTemp | Self::Ram => Color(190, 166, 242),
            Self::Gpu | Self::GpuTemp | Self::GpuHotspot | Self::Vram => Color(247, 185, 113),
            _ => Color(219, 224, 235),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetricMask(pub u32);
impl MetricMask {
    pub const CORE: Self = Self((1 << MetricId::Source as u8)
        | (1 << MetricId::RealCopied as u8)
        | (1 << MetricId::GeneratedCopied as u8)
        | (1 << MetricId::TotalCopied as u8));
    pub const GRAPHS: u32 = 1 << 20;
    pub const VALID_BITS: u32 = (1 << 21) - 1;
    pub fn graphs(self) -> bool { self.0 & Self::GRAPHS != 0 }
    pub fn set_graphs(&mut self, show: bool) {
        if show { self.0 |= Self::GRAPHS; } else { self.0 &= !Self::GRAPHS; }
    }
    pub fn migrate_legacy_custom(self) -> Self { Self(self.0 | Self::CORE.0) }
    pub fn contains(self, id: MetricId) -> bool {
        self.0 & (1 << id as u8) != 0
    }
    pub fn set(&mut self, id: MetricId, show: bool) {
        if show {
            self.0 |= 1 << id as u8;
        } else {
            self.0 &= !(1 << id as u8);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub preset: Preset,
    pub position: Position,
    pub scale_percent: u16,
    pub opacity_percent: u8,
    pub custom: MetricMask,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            preset: Preset::Fps,
            position: Position::TopLeft,
            scale_percent: 100,
            opacity_percent: 82,
            custom: MetricMask::CORE,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameState {
    #[default]
    Idle,
    Waiting,
    Live,
    Paused,
}
impl FrameState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Reposo",
            Self::Waiting => "Midiendo",
            Self::Live => "Activo",
            Self::Paused => "En pausa",
        }
    }
}
/// Values already measured by the caller. In particular physical_fps must be
/// None without validated monitor/presentation feedback. It is not X11 copies.
#[derive(Clone, Copy, Debug, Default)]
pub struct Metrics {
    pub source_fps: Option<f64>,
    pub real_copied_fps: Option<f64>,
    pub generated_ready_fps: Option<f64>,
    pub generated_copied_fps: Option<f64>,
    pub copied_fps: Option<f64>,
    pub physical_fps: Option<f64>,
    pub cpu_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub cpu_temp_c: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub gpu_hotspot_c: Option<f64>,
    pub ram_gib: Option<f64>,
    pub vram_gib: Option<f64>,
    pub copy_p50_ms: Option<f64>,
    pub copy_p95_ms: Option<f64>,
    pub gpu_p50_ms: Option<f64>,
    pub frame_p50_ms: Option<f64>,
    pub frame_p95_ms: Option<f64>,
    pub drops: Option<u64>,
    pub backlog: Option<u64>,
}
impl Metrics {
    fn number(self, id: MetricId) -> Option<f64> {
        match id {
            MetricId::Source => self.source_fps,
            MetricId::RealCopied => self.real_copied_fps,
            MetricId::GeneratedReady => self.generated_ready_fps,
            MetricId::GeneratedCopied => self.generated_copied_fps,
            MetricId::TotalCopied => self.copied_fps,
            MetricId::Physical => self.physical_fps,
            MetricId::Cpu => self.cpu_percent,
            MetricId::Gpu => self.gpu_percent,
            MetricId::CpuTemp => self.cpu_temp_c,
            MetricId::GpuTemp => self.gpu_temp_c,
            MetricId::GpuHotspot => self.gpu_hotspot_c,
            MetricId::Ram => self.ram_gib,
            MetricId::Vram => self.vram_gib,
            MetricId::CopyP50 => self.copy_p50_ms,
            MetricId::CopyP95 => self.copy_p95_ms,
            MetricId::GpuP50 => self.gpu_p50_ms,
            MetricId::FrameP50 => self.frame_p50_ms,
            MetricId::FrameP95 => self.frame_p95_ms,
            _ => None,
        }
    }
    pub fn value(self, id: MetricId, state: FrameState) -> String {
        // Never relabel missing or stale physical presentation as a measurement.
        if id == MetricId::Physical && state != FrameState::Live {
            return "N/D".into();
        }
        if !id.hardware() && state != FrameState::Live {
            return state.label().into();
        }
        if id == MetricId::Drops || id == MetricId::Backlog {
            return (if id == MetricId::Drops {
                self.drops
            } else {
                self.backlog
            })
            .map_or_else(|| "N/D".into(), |n| n.to_string());
        }
        let n = self.number(id).filter(|v| valid(id, *v));
        let Some(n) = n else {
            return "N/D".into();
        };
        match id {
            MetricId::Cpu | MetricId::Gpu => format!("{n:.0}%"),
            MetricId::CpuTemp | MetricId::GpuTemp | MetricId::GpuHotspot => format!("{n:.0} °C"),
            MetricId::Ram | MetricId::Vram => format!("{n:.1} GiB"),
            MetricId::CopyP50
            | MetricId::CopyP95
            | MetricId::GpuP50
            | MetricId::FrameP50
            | MetricId::FrameP95 => format!("{n:.1} ms"),
            _ => format!("{n:.1}"),
        }
    }
}
fn valid(id: MetricId, x: f64) -> bool {
    if !x.is_finite() {
        return false;
    }
    match id {
        MetricId::Cpu | MetricId::Gpu => (0.0..=100.0).contains(&x),
        MetricId::CpuTemp | MetricId::GpuTemp | MetricId::GpuHotspot => {
            (-273.15..=1000.0).contains(&x)
        }
        _ => (0.0..=1e9).contains(&x),
    }
}
/// Bounded history. Push at the existing HUD sample interval, once per real
/// snapshot; paused samples create gaps, they do not repeat or fabricate FPS.
/// Clear when the application/session or sampling interval changes.
pub const MAX_HISTORY: usize = 120;
#[derive(Clone, Copy)]
struct Sample {
    source: Option<f64>,
    generated: Option<f64>,
    copies: Option<f64>,
    interval: Option<f64>,
}
pub struct History {
    samples: VecDeque<Sample>,
}
impl Default for History {
    fn default() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_HISTORY),
        }
    }
}
impl History {
    pub fn clear(&mut self) {
        self.samples.clear();
    }
    pub fn len(&self) -> usize {
        self.samples.len()
    }
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
    pub fn push(&mut self, metrics: &Metrics, state: FrameState) {
        if self.samples.len() == MAX_HISTORY {
            self.samples.pop_front();
        }
        let value = |id| {
            if state == FrameState::Live {
                metrics.number(id).filter(|x| valid(id, *x))
            } else {
                None
            }
        };
        self.samples.push_back(Sample {
            source: value(MetricId::Source),
            generated: value(MetricId::GeneratedCopied),
            copies: value(MetricId::TotalCopied),
            interval: value(MetricId::FrameP50),
        });
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color(pub u8, pub u8, pub u8);
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub metric: MetricId,
    pub label: &'static str,
    pub value: String,
    pub rect: Rect,
    pub color: Color,
    pub style: CellStyle,
    pub fraction: Option<u16>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellStyle {
    Hero,
    Compact,
    Inline,
    Gauge,
}
/// A sub-pixel cubic Hermite span between consecutive real samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub from: (f64, f64),
    pub to: (f64, f64),
    slopes: (f64, f64),
}
impl Segment {
    pub fn point(self, t: f64) -> (f64, f64) {
        let t = t.clamp(0., 1.);
        let t2 = t * t;
        let t3 = t2 * t;
        let y = (2. * t3 - 3. * t2 + 1.) * self.from.1
            + (t3 - 2. * t2 + t) * self.slopes.0
            + (-2. * t3 + 3. * t2) * self.to.1
            + (t3 - t2) * self.slopes.1;
        (
            self.from.0 + (self.to.0 - self.from.0) * t,
            y.clamp(self.from.1.min(self.to.1), self.from.1.max(self.to.1)),
        )
    }
}
/// For uniformly sampled history, the harmonic mean of adjacent secants
/// yields shape-preserving slopes. At an extremum/flat interval they are zero.
/// Each run is independent; missing samples never supply a tangent.
fn tangent(a: f64, b: f64) -> f64 {
    if a == 0. || b == 0. || a.is_sign_positive() != b.is_sign_positive() {
        0.
    } else {
        2. * a * b / (a + b)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Trace {
    pub label: &'static str,
    pub color: Color,
    pub segments: Vec<Segment>,
    /// Singleton measured points between gaps, shown as dots.
    pub dots: Vec<(f64, f64)>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Graph {
    pub label: &'static str,
    pub rect: Rect,
    pub plot: Rect,
    pub legend: String,
    pub traces: Vec<Trace>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct RenderSpec {
    pub rect: Rect,
    pub status: &'static str,
    pub opacity_percent: u8,
    pub background: Color,
    pub label_color: Color,
    pub font_px: u32,
    pub cells: Vec<Cell>,
    pub graphs: Vec<Graph>,
}

const CORE: &[MetricId] = &[
    MetricId::Source,
    MetricId::RealCopied,
    MetricId::GeneratedCopied,
    MetricId::TotalCopied,
 ];
const HARDWARE: &[MetricId] = &[MetricId::Cpu, MetricId::Gpu, MetricId::Ram, MetricId::Vram];
const TEMPS: &[MetricId] = &[MetricId::CpuTemp, MetricId::GpuTemp, MetricId::GpuHotspot];
const EXTRA: &[MetricId] = &[
    MetricId::GeneratedReady,
    MetricId::CopyP50,
    MetricId::CopyP95,
    MetricId::GpuP50,
    MetricId::FrameP50,
    MetricId::FrameP95,
    MetricId::Drops,
    MetricId::Backlog,
];
impl Preset {
    /// Curated cumulative choices, retaining the serialized enum order.
    pub fn metrics(self, custom: MetricMask) -> MetricMask {
        if self == Self::Off { return MetricMask::default(); }
        if self == Self::Custom { return custom; }
        let mut mask = MetricMask::CORE;
        if matches!(self, Self::Hardware | Self::Temps | Self::Graphs | Self::Extended) {
            for id in HARDWARE { mask.set(*id, true); }
        }
        if matches!(self, Self::Temps | Self::Graphs | Self::Extended) {
            for id in TEMPS { mask.set(*id, true); }
        }
        if self == Self::Extended {
            for id in EXTRA { mask.set(*id, true); }
        }
        mask.set_graphs(matches!(self, Self::Graphs | Self::Extended));
        mask
    }
}
/// Structural support, not a claim that a sample is currently available.
/// Once a sensor has produced a valid reading, keep its row for this Meter;
/// a missing reading will display N/D rather than jumping the layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Availability(MetricMask);
impl Availability {
    pub fn supports(self, id: MetricId) -> bool {
        match id {
            MetricId::Physical => false, // no physical scan-out feedback in Frost
            MetricId::Gpu | MetricId::GpuTemp | MetricId::GpuHotspot |
            MetricId::Vram | MetricId::CpuTemp => self.0.contains(id),
            _ => true,
        }
    }
    pub fn from_metrics(metrics: &Metrics) -> Self {
        let mut result = Self::default();
        for id in [MetricId::Gpu, MetricId::GpuTemp, MetricId::GpuHotspot,
                   MetricId::Vram, MetricId::CpuTemp] {
            result.0.set(id, metrics.number(id).is_some_and(|v| valid(id, v)));
        }
        result
    }
    pub fn observe(&mut self, metrics: &Metrics) {
        self.0.0 |= Self::from_metrics(metrics).0.0;
    }
}
fn fields(preset: Preset, custom: MetricMask, availability: Availability) -> Vec<MetricId> {
    let mask = preset.metrics(custom);
    CORE.iter().chain(HARDWARE).chain(TEMPS).chain(EXTRA)
        .copied()
        .filter(|id| mask.contains(*id) && availability.supports(*id))
        .collect()
}
fn scale(px: u32, percent: u32) -> u32 {
    (px * percent).div_ceil(100)
}
/// Coordinates are absolute in the target output. Cell labels go above values.
/// A painter may choose smaller font if needed, but must preserve every label.
/// No overlay is returned if the viewport is too small even at minimum size.
/// Geometry and graph work are bounded; call at HUD cadence, not every frame.
pub fn layout(
    config: Config,
    metrics: &Metrics,
    history: &History,
    viewport: (u32, u32),
    state: FrameState,
) -> Option<RenderSpec> {
    layout_with_availability(config, metrics, history, viewport, state, Availability::from_metrics(metrics))
}
pub fn layout_with_availability(
    config: Config,
    metrics: &Metrics,
    history: &History,
    viewport: (u32,u32),
    state: FrameState,
    availability: Availability,
) -> Option<RenderSpec> {
    if config.preset == Preset::Off || config.opacity_percent == 0 {
        return None;
    }
    let (vw, vh) = viewport;
    if vw < 100 || vh < 100 {
        return None;
    }
    let ids = fields(config.preset, config.custom, availability);
    let with_graphs = config.preset.metrics(config.custom).graphs();
    if ids.is_empty() && !with_graphs { return None; }
    let hero_visible = ids.contains(&MetricId::TotalCopied);
    let small: Vec<_> = ids.iter().copied().filter(|id| matches!(id,
        MetricId::Source | MetricId::RealCopied | MetricId::GeneratedCopied)).collect();
    let extras_ids: Vec<_> = ids.iter().copied().filter(|id| !CORE.contains(id)).collect();
    let graphs_count = if with_graphs { 2 } else { 0 };
    // Compact two-tier hero band; hardware/temperature/detail rows below.
    // No repeated spreadsheet-like columns. Fit the selected preset without
    // hiding unavailable metrics or falsely treating copies as display FPS.
    let extras = extras_ids.len() as u32;
    let mut chosen = None;
    for p in (65..=u32::from(config.scale_percent.clamp(65, 200))).rev() {
        let margin = scale(10, p);
        let pad = scale(11, p);
        let body = scale(
            if config.preset == Preset::Hardware {
                342
            } else {
                304
            },
            p,
        );
        let header = scale(21, p);
        let hero = if hero_visible { scale(62, p) } else { 0 };
        let trio = if small.is_empty() { 0 } else { scale(42, p) };
        let line = scale(29, p);
        let graph_h = scale(67, p);
        let rows = extras.div_ceil(2);
        let width = body + 2 * pad;
        let height = 2 * pad + header + hero + trio + rows * line + graphs_count * graph_h;
        if width + 2 * margin <= vw && height + 2 * margin <= vh {
            chosen = Some((
                p, margin, pad, body, header, hero, trio, line, graph_h, rows, width, height,
            ));
            break;
        }
    }
    let (p, margin, pad, body, header, hero, trio, line, gh, rows, width, height) = chosen?;
    let x = match config.position {
        Position::TopLeft | Position::BottomLeft => margin,
        Position::TopCenter | Position::BottomCenter => (vw - width) / 2,
        _ => vw - width - margin,
    };
    let y = match config.position {
        Position::BottomLeft | Position::BottomCenter | Position::BottomRight => {
            vh - height - margin
        }
        _ => margin,
    };
    let rect = Rect {
        x,
        y,
        width,
        height,
    };
    let font_px = scale(17, p);
    let start = y + pad + header;
    let cx = x + pad;
    let cells = ids
        .into_iter()
        .map(|id| {
            let (r, style) = match id {
                MetricId::TotalCopied => (
                    Rect { x: cx, y: start, width: body, height: hero },
                    CellStyle::Hero,
                ),
                MetricId::Source | MetricId::RealCopied | MetricId::GeneratedCopied => {
                    let col = small.iter().position(|v| *v == id)? as u32;
                    let columns = small.len() as u32;
                    let left = body * col / columns;
                    let right = body * (col + 1) / columns;
                    (
                        Rect {
                            x: cx + left,
                            y: start + hero,
                            width: right - left,
                            height: trio,
                        },
                        CellStyle::Compact,
                    )
                }
                _ => {
                    let j = extras_ids.iter().position(|v| *v == id)? as u32;
                    let col = j % 2;
                    let left = body * col / 2;
                    let right = body * (col + 1) / 2;
                    (
                        Rect {
                            x: cx + left,
                            y: start + hero + trio + (j / 2) * line,
                            width: right - left,
                            height: line,
                        },
                        if matches!(id, MetricId::Gpu | MetricId::Cpu) {
                            CellStyle::Gauge
                        } else {
                            CellStyle::Inline
                        },
                    )
                }
            };
            let fraction = if matches!(id, MetricId::Gpu | MetricId::Cpu) {
                metrics
                    .number(id)
                    .filter(|n| valid(id, *n))
                    .map(|n| (n * 100.).round() as u16)
            } else {
                None
            };
            Some(Cell {
                metric: id,
                label: id.label(),
                value: metrics.value(id, state),
                rect: r,
                color: id.color(),
                style,
                fraction,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let mut graphs = Vec::new();
    if with_graphs {
        let gy = start + hero + trio + rows * line;
        for (i, label) in [
            "Fuente / generados / copias X11",
            "Intervalo entre copias · p50",
        ]
        .into_iter()
        .enumerate()
        {
            let gr = Rect {
                x: cx,
                y: gy + i as u32 * gh,
                width: body,
                height: gh,
            };
            let plot = Rect {
                x: gr.x + 3,
                y: gr.y + scale(21, p),
                width: gr.width - 6,
                height: gr.height - scale(24, p),
            };
            graphs.push(graph(history, gr, plot, label, i == 0, state));
        }
    }
    Some(RenderSpec {
        rect,
        status: state.label(),
        opacity_percent: config.opacity_percent.min(100),
        background: Color(13, 19, 28),
        label_color: Color(180, 193, 212),
        font_px,
        cells,
        graphs,
    })
}
fn graph(
    history: &History,
    rect: Rect,
    plot: Rect,
    label: &'static str,
    fps: bool,
    state: FrameState,
) -> Graph {
    let sample = |s: &Sample, i| match i {
        0 => s.source,
        1 => s.generated,
        2 => s.copies,
        _ => s.interval,
    };
    let ids: &[usize] = if fps { &[0, 1, 2] } else { &[3] };
    let labels = ["Fuente", "Gen. copiados", "Copias X11", "Intervalo p50"];
    let colors = [
        MetricId::Source.color(),
        MetricId::GeneratedCopied.color(),
        MetricId::TotalCopied.color(),
        Color(145, 190, 252),
    ];
    let max_value = if state == FrameState::Live {
        history
            .samples
            .iter()
            .flat_map(|s| ids.iter().filter_map(|&i| sample(s, i)))
            .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |m| m.max(v))))
    } else {
        None
    };
    let top = max_value
        .map(|m| (m / if fps { 30.0 } else { 5.0 }).ceil().max(1.0) * if fps { 30.0 } else { 5.0 });
    let traces = ids
        .iter()
        .map(|&i| {
            let mut segments = Vec::new();
            let mut dots = Vec::new();
            if let Some(top) = top {
                let gaps = MAX_HISTORY - history.samples.len();
                // Use true fractional coordinates, retaining scale and every
                // measured sample. Missing buckets break the curve.
                let samples: Vec<_> = history
                    .samples
                    .iter()
                    .enumerate()
                    .map(|(j, s)| {
                        sample(s, i).map(|v| {
                            (
                                plot.x as f64
                                    + (gaps + j) as f64 * (plot.width - 1) as f64
                                        / (MAX_HISTORY - 1) as f64,
                                plot.y as f64
                                    + (1. - (v / top).clamp(0., 1.)) * (plot.height - 1) as f64,
                            )
                        })
                    })
                    .collect();
                for j in 0..samples.len() {
                    let Some(a) = samples[j] else { continue };
                    let previous = j.checked_sub(1).and_then(|k| samples[k]);
                    let next = samples.get(j + 1).copied().flatten();
                    if previous.is_none() && next.is_none() {
                        dots.push(a);
                    }
                    let Some(b) = next else { continue };
                    let d = b.1 - a.1;
                    let after = samples.get(j + 2).copied().flatten();
                    let m0 = previous.map_or(d, |p| tangent(a.1 - p.1, d));
                    let m1 = after.map_or(d, |p| tangent(d, p.1 - b.1));
                    segments.push(Segment {
                        from: a,
                        to: b,
                        slopes: (m0, m1),
                    });
                }
            }
            Trace {
                label: labels[i],
                color: colors[i],
                segments,
                dots,
            }
        })
        .collect();
    let legend = if state != FrameState::Live {
        state.label().into()
    } else {
        top.map_or_else(
            || "N/D".into(),
            |n| format!("0 – {n:.0} {}", if fps { "/s" } else { "ms" }),
        )
    };
    Graph {
        label,
        rect,
        plot,
        legend,
        traces,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn metric() -> Metrics {
        Metrics {
            source_fps: Some(40.0),
            real_copied_fps: Some(40.0),
            generated_ready_fps: Some(48.0),
            generated_copied_fps: Some(39.0),
            copied_fps: Some(79.0),
            physical_fps: None,
            gpu_percent: Some(99.0),
            gpu_temp_c: Some(70.0),
            frame_p50_ms: Some(13.0),
            ..Default::default()
        }
    }
    fn inside(r: Rect, b: Rect) -> bool {
        r.x >= b.x
            && r.y >= b.y
            && r.x + r.width <= b.x + b.width
            && r.y + r.height <= b.y + b.height
    }
    #[test]
    fn minimal_distinguishes_rates_and_physical_unknown() {
        let s = layout(
            Config::default(),
            &metric(),
            &History::default(),
            (640, 360),
            FrameState::Live,
        )
        .unwrap();
        assert_eq!(
            s.cells.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            ["40.0", "40.0", "39.0", "79.0"]
        );
        assert_eq!(s.cells.iter().map(|c| c.metric).collect::<Vec<_>>(), CORE);
    }
    #[test]
    fn drm_hardware_labels_do_not_claim_selected_gpu() {
        for id in [MetricId::Gpu, MetricId::Vram, MetricId::GpuTemp, MetricId::GpuHotspot] {
            assert!(id.label().contains("AMD DRM"));
        }
        assert_eq!(MetricId::GpuP50.label(), "FG Vulkan p50");
        assert!(AMD_DRM_SCOPE_NOTE.contains("no necesariamente"));
        let m = Metrics::default();
        for id in [MetricId::Gpu, MetricId::Vram, MetricId::GpuTemp, MetricId::GpuHotspot] {
            assert_eq!(m.value(id, FrameState::Live), "N/D");
        }
    }
    #[test]
    fn distinguish_zero_missing_and_stale() {
        let m = Metrics {
            source_fps: Some(0.0),
            gpu_percent: Some(0.0),
            gpu_temp_c: None,
            frame_p95_ms: Some(f64::NAN),
            copied_fps: Some(-1.0),
            ..Default::default()
        };
        assert_eq!(m.value(MetricId::Source, FrameState::Live), "0.0");
        assert_eq!(m.value(MetricId::Source, FrameState::Paused), "En pausa");
        assert_eq!(m.value(MetricId::Gpu, FrameState::Paused), "0%");
        assert_eq!(m.value(MetricId::GpuTemp, FrameState::Live), "N/D");
        assert_eq!(m.value(MetricId::Physical, FrameState::Idle), "N/D");
        assert_eq!(m.value(MetricId::FrameP95, FrameState::Live), "N/D");
        assert_eq!(m.value(MetricId::TotalCopied, FrameState::Live), "N/D");
    }
    #[test]
    fn positions_and_scales_fit_and_no_overlap() {
        for preset in Preset::ALL {
            for position in Position::ALL {
                for viewport in [(640, 360), (1280, 720), (824, 550), (2560, 1440)] {
                    for scale_percent in [0, 65, 100, 150, 200, 65535] {
                        let c = Config {
                            preset,
                            position,
                            scale_percent,
                            custom: MetricMask(u32::MAX),
                            ..Default::default()
                        };
                        let Some(s) = layout(
                            c,
                            &metric(),
                            &History::default(),
                            viewport,
                            FrameState::Live,
                        ) else {
                            assert_eq!(preset, Preset::Off);
                            continue;
                        };
                        assert!(inside(
                            s.rect,
                            Rect {
                                x: 0,
                                y: 0,
                                width: viewport.0,
                                height: viewport.1
                            }
                        ));
                        assert!(s.cells.iter().all(|c| inside(c.rect, s.rect)));
                        for (i, a) in s.cells.iter().enumerate() {
                            for b in &s.cells[0..i] {
                                assert!(
                                    a.rect.x + a.rect.width <= b.rect.x
                                        || b.rect.x + b.rect.width <= a.rect.x
                                        || a.rect.y + a.rect.height <= b.rect.y
                                        || b.rect.y + b.rect.height <= a.rect.y
                                );
                            }
                        }
                        assert!(s
                            .graphs
                            .iter()
                            .all(|g| inside(g.rect, s.rect) && inside(g.plot, g.rect)));
                    }
                }
            }
        }
    }
    #[test]
    fn unavailable_rows_stay_hidden_and_missing_supported_rows_stay_put() {
        let c = Config { preset: Preset::Extended, ..Default::default() };
        let empty = Metrics::default();
        let a = layout(c, &empty, &History::default(), (640,360), FrameState::Live).unwrap();
        assert!(!a.cells.iter().any(|c| matches!(c.metric,
            MetricId::Gpu | MetricId::GpuTemp | MetricId::GpuHotspot | MetricId::Vram | MetricId::Physical)));
        let mut avail = Availability::default();
        avail.observe(&Metrics { gpu_percent: Some(0.), ..Default::default() });
        let b = layout_with_availability(c, &empty, &History::default(), (640,360), FrameState::Live, avail).unwrap();
        let gpu = b.cells.iter().find(|c| c.metric == MetricId::Gpu).unwrap();
        assert_eq!(gpu.value, "N/D");
        assert!(!b.cells.iter().any(|c| c.metric == MetricId::GpuHotspot));
        let mut mask = MetricMask::default();
        mask.set(MetricId::GeneratedCopied, true);
        mask.set_graphs(true);
        let x = layout(Config { preset: Preset::Custom, custom: mask, ..Default::default() },
            &Metrics { generated_copied_fps: Some(0.), ..Default::default() }, &History::default(),
            (640,360), FrameState::Live).unwrap();
        assert_eq!(x.cells.len(), 1);
        assert_eq!(x.cells[0].value, "0.0");
        assert_eq!(x.graphs.len(), 2);
    }
    #[test]
    fn history_bounded_gapped_and_paused() {
        let mut h = History::default();
        for _ in 0..250 {
            h.push(&metric(), FrameState::Live);
        }
        assert_eq!(h.len(), MAX_HISTORY);
        h.clear();
        h.push(&metric(), FrameState::Live);
        h.push(&metric(), FrameState::Live);
        h.push(&metric(), FrameState::Paused);
        h.push(&metric(), FrameState::Live);
        let c = Config {
            preset: Preset::Graphs,
            ..Default::default()
        };
        let s = layout(c, &metric(), &h, (640, 360), FrameState::Live).unwrap();
        assert_eq!(s.graphs[0].traces[0].segments.len(), 1);
        assert!(s
            .graphs
            .iter()
            .flat_map(|g| g
                .traces
                .iter()
                .flat_map(move |t| t.segments.iter().map(move |s| (g.plot, s))))
            .all(
                |(p, s)| [s.from, s.to].into_iter().all(|(x, y)| x >= p.x as f64
                    && y >= p.y as f64
                    && x < (p.x + p.width) as f64
                    && y < (p.y + p.height) as f64)
            ));
        assert_eq!(s.graphs[0].traces[0].dots.len(), 1);
        let paused = layout(c, &metric(), &h, (640, 360), FrameState::Paused).unwrap();
        assert!(paused.graphs.iter().all(|g| g
            .traces
            .iter()
            .all(|t| t.segments.is_empty() && t.dots.is_empty())));
    }
    #[test]
    fn monotone_cubic_anchors_samples_and_never_overshoots() {
        let mut h = History::default();
        for v in [10., 20., 20., 5., 90., 70., 71., 72.] {
            h.push(
                &Metrics {
                    source_fps: Some(v),
                    ..metric()
                },
                FrameState::Live,
            );
        }
        let s = layout(
            Config {
                preset: Preset::Graphs,
                ..Default::default()
            },
            &metric(),
            &h,
            (2560, 1440),
            FrameState::Live,
        )
        .unwrap();
        let seg = &s.graphs[0].traces[0].segments;
        assert_eq!(seg.len(), 7);
        for span in seg {
            assert_eq!(span.point(0.), span.from);
            assert_eq!(span.point(1.), span.to);
            let mut previous = span.from.1;
            for step in 1..=64 {
                let y = span.point(step as f64 / 64.).1;
                assert!(y >= span.from.1.min(span.to.1) && y <= span.from.1.max(span.to.1));
                assert!(if span.to.1 >= span.from.1 {
                    y + 1e-8 >= previous
                } else {
                    y <= previous + 1e-8
                });
                previous = y;
            }
        }
        for pair in seg.windows(2) {
            assert_eq!(pair[0].to, pair[1].from);
            assert_eq!(pair[0].slopes.1, pair[1].slopes.0);
        }
        assert_eq!(seg[1].slopes, (0., 0.));
    }
    #[test]
    fn custom_exact_selection_and_legacy_migration() {
        let mut custom = MetricMask::default();
        custom.set(MetricId::Gpu, true);
        let s = layout(
            Config {
                preset: Preset::Custom,
                custom,
                ..Default::default()
            },
            &metric(),
            &History::default(),
            (640, 360),
            FrameState::Live,
        )
        .unwrap();
        assert_eq!(s.cells.len(), 1);
        assert!(custom.migrate_legacy_custom().contains(MetricId::TotalCopied));
        assert!(custom.migrate_legacy_custom().contains(MetricId::Gpu));
        assert!(custom.migrate_legacy_custom().contains(MetricId::GeneratedCopied));
        assert_eq!(s.cells.last().unwrap().metric, MetricId::Gpu);
        assert!(layout(
            Config {
                preset: Preset::Off,
                ..Default::default()
            },
            &metric(),
            &History::default(),
            (640, 360),
            FrameState::Live
        )
        .is_none());
        assert!(layout(
            Config::default(),
            &metric(),
            &History::default(),
            (1, 1),
            FrameState::Live
        )
        .is_none());
    }
}
