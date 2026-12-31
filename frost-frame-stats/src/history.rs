//! Bounded sampled history for HUD graphs. A fixed grid preserves explicit
//! gaps when a reporting tick is missed. Copies/submissions are not invented
//! physical FPS. Complete compositor feedback confirms a submission cohort,
//! not panel scan-out. Use push_x11_capture for the capture/copy proxy.
//! All pipeline rates and latency quantiles come from `rolling::Snapshot`.
//! External CPU/GPU/memory/temperature readings are optional and never sampled
//! here. The owner invokes this at 500 ms or 1 s, not per render frame.
//!
//! Storage is allocated once on construction. A late clock jump retains only the
//! bounded newest buckets; no allocation or per-missed-tick loop is necessary.
//! Reset with a new epoch on session/target/resolution changes so graphs never
//! connect samples across incompatible sources.
use crate::rolling::Snapshot;
use std::{collections::VecDeque, time::Duration};

const MAX_SLOTS: usize = 2048;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub period: Duration,
    pub capacity: usize,
}
impl Config {
    /// Inclusive grid: a 60s horizon at 500ms holds up to 121 buckets.
    pub fn for_window(window: Duration, period: Duration) -> Option<Self> {
        if period.is_zero() || window.is_zero() {
            return None;
        }
        let capacity = usize::try_from(
            window
                .as_nanos()
                .div_ceil(period.as_nanos())
                .checked_add(1)?,
        )
        .ok()?;
        let config = Self { period, capacity };
        config.valid().then_some(config)
    }
    fn valid(self) -> bool {
        !self.period.is_zero() && (2..=MAX_SLOTS).contains(&self.capacity)
    }
}

/// These fields describe actual measurements provided by a telemetry source.
/// Memory is in bytes. Temperatures are milli-degrees C, not guessed sensor
/// values. CPU system utilization and CPU process usage are different scales.
#[derive(Clone, Copy, Debug, Default)]
pub struct HardwareSample {
    pub cpu_busy_percent: Option<f64>,
    pub gpu_busy_percent: Option<f64>,
    pub cpu_temperature_millic: Option<i64>,
    pub gpu_temperature_millic: Option<i64>,
    pub ram_used_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub process_cpu_percent_one_core: Option<f64>,
    pub process_rss_bytes: Option<u64>,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Input {
    pub rolling: Option<Snapshot>,
    pub hardware: HardwareSample,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum Metric {
    /// Instrumented originals only. Capture proxies use CaptureProxyFps.
    SourceFps,
    GeneratedCopiedFps,
    TotalCopiedFps,
    ConfirmedFps,
    SourceFrameP95Ms,
    CopiedFrameP95Ms,
    CaptureToCopyP95Ms,
    GpuTimeP95Ms,
    CaptureDrops,
    PlannerDrops,
    RendererDrops,
    Backlog,
    CpuLoad,
    GpuLoad,
    CpuTemperature,
    GpuTemperature,
    RamUsedGiB,
    VramUsedGiB,
    ProcessCpuOneCore,
    ProcessRssGiB,
    /// Observed captures per second; duplicate filtering and polling affect it.
    CaptureProxyFps,
    CaptureProxyP95Ms,
}
const COUNT: usize = 22;
impl Metric {
    pub const ALL: [Self; COUNT] = [
        Self::SourceFps,
        Self::GeneratedCopiedFps,
        Self::TotalCopiedFps,
        Self::ConfirmedFps,
        Self::SourceFrameP95Ms,
        Self::CopiedFrameP95Ms,
        Self::CaptureToCopyP95Ms,
        Self::GpuTimeP95Ms,
        Self::CaptureDrops,
        Self::PlannerDrops,
        Self::RendererDrops,
        Self::Backlog,
        Self::CpuLoad,
        Self::GpuLoad,
        Self::CpuTemperature,
        Self::GpuTemperature,
        Self::RamUsedGiB,
        Self::VramUsedGiB,
        Self::ProcessCpuOneCore,
        Self::ProcessRssGiB,
        Self::CaptureProxyFps,
        Self::CaptureProxyP95Ms,
    ];
    pub fn unit(self) -> Unit {
        match self {
            Self::SourceFps
            | Self::CaptureProxyFps
            | Self::GeneratedCopiedFps
            | Self::TotalCopiedFps
            | Self::ConfirmedFps => Unit::PerSecond,
            Self::SourceFrameP95Ms
            | Self::CaptureProxyP95Ms
            | Self::CopiedFrameP95Ms
            | Self::CaptureToCopyP95Ms
            | Self::GpuTimeP95Ms => Unit::Milliseconds,
            Self::CaptureDrops | Self::PlannerDrops | Self::RendererDrops | Self::Backlog => {
                Unit::Count
            }
            Self::CpuLoad | Self::GpuLoad | Self::ProcessCpuOneCore => Unit::Percent,
            Self::CpuTemperature | Self::GpuTemperature => Unit::Celsius,
            Self::RamUsedGiB | Self::VramUsedGiB | Self::ProcessRssGiB => Unit::GiB,
        }
    }
    /// Neutral readout; UI can localize the label, and must distinguish copies,
    /// source frames, confirmations and hardware units rather than calling all
    /// of them physical FPS.
    pub fn format(self, value: Option<f64>) -> String {
        let Some(v) = value.filter(|n| n.is_finite()) else {
            return "N/D".into();
        };
        match self.unit() {
            Unit::PerSecond => format!("{v:.1}/s"),
            Unit::Milliseconds => format!("{v:.1} ms"),
            Unit::Count => format!("{v:.0}"),
            Unit::Percent => format!("{v:.1}%"),
            Unit::Celsius => format!("{v:.1} °C"),
            Unit::GiB => format!("{v:.2} GiB"),
        }
    }
    fn fixed_percent(self) -> bool {
        matches!(self, Self::CpuLoad | Self::GpuLoad)
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unit {
    PerSecond,
    Milliseconds,
    Count,
    Percent,
    Celsius,
    GiB,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GraphPoint {
    /// Position on the fixed graph time axis.
    pub at: Duration,
    /// Actual reporting sample time, or None for a missed reporting bucket.
    pub sampled_at: Option<Duration>,
    /// None means no valid observation; graph strokes must break at gaps.
    pub value: Option<f64>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale {
    pub min: f64,
    pub max: f64,
}
impl Scale {
    /// Return position in [0,1] only for an actual finite observation. Fixed
    /// system CPU/GPU percent scales are not applied to process multicore CPU.
    pub fn normalize(self, value: Option<f64>) -> Option<f32> {
        if !self.min.is_finite() || !self.max.is_finite() || self.max <= self.min {
            return None;
        }
        let v = value.filter(|n| n.is_finite())?;
        Some(((v - self.min) / (self.max - self.min)).clamp(0., 1.) as f32)
    }
}

#[derive(Clone, Copy)]
struct Row {
    bucket: u128,
    at: Duration,
    sampled_at: Option<Duration>,
    values: [Option<f64>; COUNT],
}
impl Row {
    fn gap(bucket: u128, at: Duration) -> Self {
        Self {
            bucket,
            at,
            sampled_at: None,
            values: [None; COUNT],
        }
    }
    fn point(&self, metric: Metric) -> GraphPoint {
        GraphPoint {
            at: self.at,
            sampled_at: self.sampled_at,
            value: self.values[metric as usize],
        }
    }
}

pub struct History {
    config: Config,
    epoch: u64,
    start: Duration,
    last: Duration,
    last_sample: Option<Duration>,
    rows: VecDeque<Row>,
}
impl History {
    pub fn new(config: Config, epoch: u64, start: Duration) -> Option<Self> {
        if !config.valid() {
            return None;
        }
        Some(Self {
            config,
            epoch,
            start,
            last: start,
            last_sample: None,
            rows: VecDeque::with_capacity(config.capacity),
        })
    }
    pub fn capacity(&self) -> usize {
        self.config.capacity
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    /// Clear at session/target/resolution replacement while retaining storage.
    /// Reject reused/backwards epochs; a new epoch has its own time origin.
    pub fn reset(&mut self, epoch: u64, start: Duration) -> bool {
        if epoch <= self.epoch {
            return false;
        }
        self.epoch = epoch;
        self.start = start;
        self.last = start;
        self.last_sample = None;
        self.rows.clear();
        true
    }
    fn bucket_at(&self, index: u128) -> Duration {
        // index derives from an existing valid elapsed Duration, so multiplying
        // it by its period cannot exceed that Duration's representable value.
        let ns = index * self.config.period.as_nanos();
        self.start + Duration::new((ns / 1_000_000_000) as u64, (ns % 1_000_000_000) as u32)
    }
    fn push_gap(&mut self, index: u128) {
        if self.rows.len() == self.config.capacity {
            self.rows.pop_front();
        }
        self.rows.push_back(Row::gap(index, self.bucket_at(index)));
    }
    /// Update graph time even without a complete report. Missing elapsed grid
    /// positions become None; repeated advance calls in a sampled bucket do
    /// not clear the sample. A backwards timestamp or stale epoch is rejected.
    pub fn advance(&mut self, epoch: u64, at: Duration) -> bool {
        if epoch != self.epoch || at < self.last {
            return false;
        }
        let Some(elapsed) = at.checked_sub(self.start) else {
            return false;
        };
        let index = elapsed.as_nanos() / self.config.period.as_nanos();
        let oldest = index.saturating_sub((self.config.capacity - 1) as u128);
        let begin = match self.rows.back() {
            Some(r) if r.bucket == index => {
                self.last = at;
                return true;
            }
            Some(r) if r.bucket < oldest => {
                self.rows.clear();
                oldest
            }
            Some(r) => r.bucket + 1,
            None => oldest,
        };
        for i in begin..=index {
            self.push_gap(i);
        }
        self.last = at;
        true
    }
    /// X11 capture + XCopyArea only. Timestamp the report at measurement,
    /// not repaint time. Neither capture nor drawable verification establishes
    /// application FPS or compositor presentation. Keep gaps in those series.
    pub fn push_x11_capture(&mut self, epoch: u64, at: Duration, input: Input) -> bool {
        if !self.push(epoch, at, input) {
            return false;
        }
        let values = &mut self.rows.back_mut().unwrap().values;
        values[Metric::CaptureProxyFps as usize] = values[Metric::SourceFps as usize].take();
        values[Metric::CaptureProxyP95Ms as usize] =
            values[Metric::SourceFrameP95Ms as usize].take();
        values[Metric::ConfirmedFps as usize] = None;
        true
    }

    /// For instrumented originals (or hardware only). Use push_x11_capture
    /// for uninstrumented capture. One actual observation, replacing an earlier report in the same time
    /// bucket rather than adding an extra graph point. Exact duplicate report
    /// timestamps and backwards clocks are rejected. No allocation here.
    pub fn push(&mut self, epoch: u64, at: Duration, input: Input) -> bool {
        if self.last_sample >= Some(at) || !self.advance(epoch, at) {
            return false;
        }
        let row = self.rows.back_mut().expect("advance created a bucket");
        row.sampled_at = Some(at);
        row.values = values(input);
        self.last_sample = Some(at);
        true
    }
    pub fn series(
        &self,
        metric: Metric,
    ) -> impl DoubleEndedIterator<Item = GraphPoint> + ExactSizeIterator + '_ {
        self.rows.iter().map(move |row| row.point(metric))
    }
    /// The last grid position, even if it is missing. Do NOT fall back to a
    /// previous known value when the reporting source becomes unavailable.
    pub fn latest(&self, metric: Metric) -> Option<GraphPoint> {
        self.rows.back().map(|r| r.point(metric))
    }
    /// Suggested graph range based only on valid retained observations. Units
    /// remain the metric's own; no cross-unit normalization of physical data.
    pub fn scale(&self, metric: Metric) -> Option<Scale> {
        let mut valid = self.series(metric).filter_map(|p| p.value);
        let first = valid.next()?;
        if metric.fixed_percent() {
            return Some(Scale { min: 0., max: 100. });
        }
        let (min, max) = valid.fold((first, first), |(a, b), v| (a.min(v), b.max(v)));
        // Keep zero meaningful, but permit below-zero temperature readings and
        // sensible headroom for positive rates/utilization/time.
        let low = if min < 0. { -nice_top(min.abs()) } else { 0. };
        let top = max.max(0.);
        let high = nice_top(if top <= f64::MAX / 1.05 {
            top * 1.05
        } else {
            top
        });
        (high > low).then_some(Scale {
            min: low,
            max: high,
        })
    }
}

fn nice_top(v: f64) -> f64 {
    // Round up to 1/2/5×10^n. For an all-zero series, 1 is an axis bound not
    // an invented observation. Very small/large values remain finite.
    if !(v > 0. && v.is_finite()) {
        return 1.;
    }
    let power = 10f64.powf(v.log10().floor());
    let scaled = v / power;
    let candidate = [1., 2., 5., 10.]
        .into_iter()
        .find(|x| *x >= scaled)
        .unwrap_or(10.)
        * power;
    if candidate.is_finite() && candidate >= v {
        candidate
    } else {
        v
    }
}
fn valid_nonneg(v: Option<f64>) -> Option<f64> {
    v.filter(|n| n.is_finite() && *n >= 0.)
}
fn valid_percent(v: Option<f64>) -> Option<f64> {
    v.filter(|n| (0.0..=100.).contains(n))
}
fn temperature(v: Option<i64>) -> Option<f64> {
    v.filter(|n| (-100_000..=300_000).contains(n))
        .map(|n| n as f64 / 1000.)
}
fn ms(d: Option<Duration>) -> Option<f64> {
    d.map(|t| t.as_secs_f64() * 1000.)
}
fn count(n: u64) -> Option<f64> {
    (n <= 1u64 << 53).then_some(n as f64)
}
fn gib(n: Option<u64>) -> Option<f64> {
    n.map(|v| v as f64 / (1u64 << 30) as f64)
}
fn values(input: Input) -> [Option<f64>; COUNT] {
    let mut out = [None; COUNT];
    let mut set = |metric: Metric, value: Option<f64>| out[metric as usize] = value;
    if let Some(s) = input.rolling {
        let rate = |r: crate::rolling::Rate| {
            if r.complete {
                valid_nonneg(r.per_second)
            } else {
                None
            }
        };
        set(Metric::SourceFps, rate(s.source));
        set(Metric::GeneratedCopiedFps, rate(s.generated_submitted));
        set(Metric::TotalCopiedFps, rate(s.submitted));
        if s.feedback.complete && s.confirmed.complete {
            set(Metric::ConfirmedFps, rate(s.confirmed));
        }
        set(Metric::SourceFrameP95Ms, ms(s.source_pacing.gaps.p95));
        set(Metric::CopiedFrameP95Ms, ms(s.submission_pacing.gaps.p95));
        if s.capture_to_submit.missing == 0 {
            set(
                Metric::CaptureToCopyP95Ms,
                ms(s.capture_to_submit.samples.p95),
            );
        }
        set(Metric::GpuTimeP95Ms, ms(s.gpu_time.p95));
        if s.drops.complete {
            set(Metric::CaptureDrops, count(s.drops.capture));
            set(Metric::PlannerDrops, count(s.drops.planner));
            set(Metric::RendererDrops, count(s.drops.renderer));
        }
        set(
            Metric::Backlog,
            s.backlog
                .and_then(|n| u64::try_from(n).ok())
                .and_then(count),
        );
    }
    let h = input.hardware;
    set(Metric::CpuLoad, valid_percent(h.cpu_busy_percent));
    set(Metric::GpuLoad, valid_percent(h.gpu_busy_percent));
    set(
        Metric::CpuTemperature,
        temperature(h.cpu_temperature_millic),
    );
    set(
        Metric::GpuTemperature,
        temperature(h.gpu_temperature_millic),
    );
    set(Metric::RamUsedGiB, gib(h.ram_used_bytes));
    set(Metric::VramUsedGiB, gib(h.vram_used_bytes));
    set(
        Metric::ProcessCpuOneCore,
        valid_nonneg(h.process_cpu_percent_one_core),
    );
    set(Metric::ProcessRssGiB, gib(h.process_rss_bytes));
    out
}

#[cfg(test)]
mod tests;
