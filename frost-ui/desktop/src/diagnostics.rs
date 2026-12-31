//! Opt-in local pipeline diagnostics. No names, paths, pixels, process IDs,
//! or network. A line per active second (or end-of-surface partial second).
//! All throughput numbers are observed X11 copies, not physical scan-out.
use crate::live::{CaptureHealth, Stats};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    Capture,
    Readback,
    Convert,
    GpuWall,
    Scale,
    Upload,
    Present,
}
const STAGES: usize = 7;
#[derive(Clone, Copy, Debug, Default)]
pub struct StageTiming {
    pub count: u64,
    pub total_ms: f64,
    pub max_ms: f64,
}
impl StageTiming {
    pub fn mean_ms(self) -> Option<f64> {
        (self.count > 0).then(|| self.total_ms / self.count as f64)
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct StageSnapshot {
    pub span_ms: f64,
    pub capture: StageTiming,
    pub readback: StageTiming,
    pub convert: StageTiming,
    pub gpu_wall: StageTiming,
    pub scale: StageTiming,
    pub upload: StageTiming,
    pub present: StageTiming,
    /// Measured admission sample from the actual FG backend, never DRM context.
    pub gpu_busy_percent: Option<u32>,
    /// Optional unique AMD DRM controller load, only for contextual baseline.
    pub amd_drm_busy_percent: Option<u32>,
}
#[derive(Clone, Copy, Default)]
struct Counters {
    samples: u64,
    captured: u64,
    duplicate: u64,
    generated_ready: u64,
    generated: u64,
    real: u64,
    busy: u64,
    cut: u64,
    deadline: u64,
    confidence: u64,
    unknown: u64,
    backlog: u64,
    no_gain: u64,
    latency_budget: u64,
    source_rate: u64,
    budget_unknown: u64,
    dropped_real: u64,
    dropped_generated: u64,
    gpu_ms: f64,
}
impl From<&Stats> for Counters {
    fn from(s: &Stats) -> Self {
        Self {
            samples: s.capture_samples,
            captured: s.captured,
            duplicate: s.duplicate_samples,
            generated_ready: s.generated_ready,
            generated: s.generated,
            real: s.source,
            busy: s.skip_busy,
            cut: s.skip_cut,
            deadline: s.skip_deadline,
            confidence: s.skip_confidence,
            unknown: s.skip_unknown,
            backlog: s.skip_backlog,
            no_gain: s.skip_no_gain,
            latency_budget: s.skip_latency_budget,
            source_rate: s.skip_source_rate,
            budget_unknown: s.skip_budget_unknown,
            dropped_real: s.dropped_originals,
            dropped_generated: s.dropped_generations,
            gpu_ms: s.gpu_ms,
        }
    }
}

pub(crate) struct Diagnostics {
    enabled: bool,
    mode: &'static str,
    epoch: u64,
    began: Instant,
    counters: Counters,
    stages: [StageTiming; STAGES],
    cached: Option<StageSnapshot>,
    busy: Option<u32>,
    amd_drm_busy_path: Option<std::path::PathBuf>,
}
// The legacy AMD DRM controller is contextual only. It may differ from
// the selected Frost device, including a non-display Vulkan adapter.
fn drm_context_allowed(stats: &Stats) -> bool {
    stats.requested_gpu.is_none() && stats.fg_device.is_none() && stats.scaling_device.is_none()
}
impl Diagnostics {
    pub(crate) fn new(mode: &'static str, epoch: u64, stats: &Stats) -> Self {
        Self::new_with_display_busy(mode, epoch, stats, drm_context_allowed(stats))
    }

    #[cfg(any(feature = "async-x2-experimental", feature = "gpu-scaling-experimental"))]
    pub(crate) fn new_pinned(mode: &'static str, epoch: u64, stats: &Stats) -> Self {
        // The worker is authoritative, even if its counter is unavailable.
        // Never manufacture utilization from a different display adapter.
        Self::new_with_display_busy(mode, epoch, stats, false)
    }

    fn new_with_display_busy(mode: &'static str, epoch: u64, stats: &Stats, allow_display_busy: bool) -> Self {
        let enabled = std::env::var("FROST_DIAGNOSTICS").as_deref() == Ok("1");
        let this = Self {
            enabled,
            mode,
            epoch,
            began: Instant::now(),
            counters: stats.into(),
            stages: [StageTiming::default(); STAGES],
            cached: None,
            busy: None,
            amd_drm_busy_path: if enabled && allow_display_busy {
                frost_telemetry::Reader("/".into())
                    .amd_display()
                    .map(|bdf| {
                        std::path::PathBuf::from("/sys/bus/pci/devices")
                            .join(bdf)
                            .join("gpu_busy_percent")
                    })
            } else {
                None
            },
        };
        if enabled {
            eprintln!(
                "FROST_DIAG {{\"event\":\"epoch_start\",\"mode\":\"{}\",\"epoch\":{}}}",
                mode, epoch
            );
        }
        this
    }
    // Test-only: collect the exact existing stage measurements without
    // interval logging or consulting any GPU device counters.
    #[cfg(all(test, feature = "shm-capture-experimental"))]
    pub(crate) fn for_capture_benchmark() -> Self {
        Self {
            enabled: true,
            mode: "capture-benchmark",
            epoch: 0,
            began: Instant::now(),
            counters: Counters::default(),
            stages: [StageTiming::default(); STAGES],
            cached: None,
            busy: None,
            amd_drm_busy_path: None,
        }
    }

    #[cfg(all(test, feature = "shm-capture-experimental"))]
    pub(crate) fn take_capture_benchmark_sample(&mut self) -> [StageTiming; 3] {
        let [capture, readback, convert, gpu, scale, upload, present] =
            std::mem::take(&mut self.stages);
        assert_eq!([gpu.count, scale.count, upload.count, present.count], [0; 4]);
        [capture, readback, convert]
    }

    pub(crate) fn begin(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }
    pub(crate) fn stage(&mut self, stage: Stage, began: Option<Instant>) {
        if let Some(began) = began {
            self.record(stage, began.elapsed());
        }
    }
    pub(crate) fn record(&mut self, stage: Stage, d: Duration) {
        if self.enabled {
            let x = &mut self.stages[stage as usize];
            let ms = d.as_secs_f64() * 1000.;
            x.count += 1;
            x.total_ms += ms;
            x.max_ms = x.max_ms.max(ms);
        }
    }
    /// A measured GPU admission sample, not average desktop usage. Never read
    /// sysfs more frequently just to log; use the existing render sample.
    pub(crate) fn busy(&mut self, busy: Option<u32>) {
        if self.enabled {
            self.busy = busy.filter(|&b| b <= 100);
        }
    }
    pub(crate) fn due(&self) -> bool {
        self.enabled && self.began.elapsed() >= Duration::from_secs(1)
    }
    pub(crate) fn sample(&mut self, s: &Stats, force: bool) -> Option<StageSnapshot> {
        if !self.enabled {
            return None;
        }
        let span = self.began.elapsed();
        if !force && span < Duration::from_secs(1) {
            return self.cached;
        }
        let now = Counters::from(s);
        let old = self.counters;
        let [capture, readback, convert, gpu_wall, scale, upload, present] = self.stages;
        // Scope is explicit: a missing backend sample stays missing. The
        // contextual AMD DRM reading can never fill the backend counter.
        let measured_busy = self.busy.filter(|&p| p <= 100);
        let amd_drm_busy = self.amd_drm_busy_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok()?.trim().parse::<u32>().ok())
            .filter(|&p| p <= 100);
        let snap = StageSnapshot {
            span_ms: span.as_secs_f64() * 1000.,
            capture,
            readback,
            convert,
            gpu_wall,
            scale,
            upload,
            present,
            gpu_busy_percent: measured_busy,
            amd_drm_busy_percent: amd_drm_busy,
        };
        let health = match s.health {
            CaptureHealth::Waiting => "waiting",
            CaptureHealth::Live => "live",
            CaptureHealth::UnchangedPassthrough => "passthrough_unchanged",
            CaptureHealth::Reacquiring => "reacquiring",
            CaptureHealth::HiddenTarget => "hidden",
        };
        fn num(x: Option<u32>) -> String {
            x.map_or_else(|| "null".into(), |x| x.to_string())
        }
        fn rate(x: Option<f64>) -> String {
            x.filter(|x| x.is_finite())
                .map_or_else(|| "null".into(), |x| format!("{x:.3}"))
        }
        let latency = s
            .rolling
            .and_then(|r| r.capture_to_submit.samples.p95)
            .map(|t| t.as_secs_f64() * 1000.);
        let reason = s
            .budget_report
            .and_then(|r| r.reason)
            .map_or_else(|| "null".into(), |v| format!("\"{v:?}\""));
        let advice = s
            .budget_report
            .map_or_else(|| "null".into(), |r| format!("\"{:?}\"", r.advice));
        let flag = |x: Option<bool>| x.map_or_else(|| "null".into(), |x| x.to_string());
        fn fmt(t: StageTiming) -> String {
            format!(
                "{{\"n\":{},\"sum_ms\":{:.3},\"max_ms\":{:.3}}}",
                t.count, t.total_ms, t.max_ms
            )
        }
        let backlog = s.rolling.and_then(|r| r.backlog).map(|n| n as u32);
        let delta = |a: u64, b: u64| a.saturating_sub(b);
        eprintln!(
            concat!(
                "FROST_DIAG {{\"event\":\"{}\",\"mode\":\"{}\",\"epoch\":{},\"span_ms\":{:.2},\"health\":\"{}\",",
                "\"capture_samples\":{},\"captured\":{},\"duplicates\":{},\"source_missed\":null,\"generated_ready\":{},\"generated_copied\":{},\"original_copied\":{},\"physical_refresh\":null,",
                "\"skip_busy\":{},\"skip_cut\":{},\"skip_deadline\":{},\"skip_confidence\":{},\"skip_unknown\":{},\"skip_backlog\":{},\"skip_no_gain\":{},\"skip_latency_budget\":{},\"skip_source_rate\":{},\"skip_budget_unknown\":{},\"dropped_original\":{},\"dropped_generated\":{},\"backlog\":{},\"gpu_busy_percent\":{},\"amd_drm_busy_percent\":{},\"gpu_dispatch_sum_ms\":{:.3},",
                "\"baseline_copies_fps\":{},\"processed_copies_fps\":{},\"calibrating_baseline\":{},\"capture_to_copy_p95_ms\":{},\"budget_reason\":{},\"budget_advice\":{},\"budget_dispatched\":{},\"budget_completed\":{},",
                "\"capture\":{},\"readback\":{},\"convert\":{},\"gpu_wall\":{},\"scale\":{},\"upload\":{},\"present\":{}}}"
            ),
            if force { "epoch_end" } else { "interval" },
            self.mode,
            self.epoch,
            snap.span_ms,
            health,
            delta(now.samples, old.samples),
            delta(now.captured, old.captured),
            delta(now.duplicate, old.duplicate),
            delta(now.generated_ready, old.generated_ready),
            delta(now.generated, old.generated),
            delta(now.real, old.real),
            delta(now.busy, old.busy),
            delta(now.cut, old.cut),
            delta(now.deadline, old.deadline),
            delta(now.confidence, old.confidence),
            delta(now.unknown, old.unknown),
            delta(now.backlog, old.backlog),
            delta(now.no_gain, old.no_gain),
            delta(now.latency_budget, old.latency_budget),
            delta(now.source_rate, old.source_rate),
            delta(now.budget_unknown, old.budget_unknown),
            delta(now.dropped_real, old.dropped_real),
            delta(now.dropped_generated, old.dropped_generated),
            num(backlog),
            num(measured_busy),
            num(amd_drm_busy),
            (now.gpu_ms - old.gpu_ms).max(0.),
            rate(s.baseline_fps),
            rate(s.processed_copy_fps),
            s.calibrating_baseline,
            rate(latency),
            reason,
            advice,
            flag(s.budget_report.map(|r| r.dispatched)),
            flag(s.budget_report.map(|r| r.completed)),
            fmt(capture),
            fmt(readback),
            fmt(convert),
            fmt(gpu_wall),
            fmt(scale),
            fmt(upload),
            fmt(present)
        );
        if let Some(lookahead) = s.pilot_lookahead {
            let baseline = s.baseline_original_latency_p95.map(|v| v.as_secs_f64() * 1000.);
            let processed = s.processed_original_latency_p95.map(|v| v.as_secs_f64() * 1000.);
            eprintln!(
                "FROST_ASYNC_X2_METRICS {{\"epoch\":{},\"configured_lookahead_ms\":{:.3},\"baseline_original_p95_ms\":{},\"processed_original_p95_ms\":{},\"additional_original_p95_ms\":{},\"absolute_copy_p95_ms\":{},\"baseline_copies_fps\":{},\"processed_copies_fps\":{},\"physical_presented\":null}}",
                self.epoch,
                lookahead.as_secs_f64() * 1000.,
                rate(baseline),
                rate(processed),
                rate(baseline.zip(processed).map(|(a,b)| b-a)),
                rate(latency),
                rate(s.baseline_fps),
                rate(s.processed_copy_fps)
            );
        }
        self.began = Instant::now();
        self.counters = now;
        self.stages = [StageTiming::default(); STAGES];
        self.cached = Some(snap);
        self.busy = None;
        Some(snap)
    }
}

/// Decision model for legacy X2: preserve originals on a constrained renderer.
/// The half-frame sleep remains bounded by the estimated next source period.
#[derive(Default)]
pub(crate) struct Pacer {
    period: Option<Duration>,
    gpu_wall: Option<Duration>,
    gpu_time: Option<Duration>,
    gpu_last: Option<Instant>,
    gpu_samples: [Duration; 8],
    gpu_times: [Duration; 8],
    gpu_pos: usize,
    copy_samples: [Duration; 8],
    copy_pos: usize,
    copy: Option<Duration>,
    capture: Option<Duration>,
    #[cfg(feature = "async-x2-experimental")]
    capture_samples: [Duration; 8],
    #[cfg(feature = "async-x2-experimental")]
    capture_pos: usize,
}
impl Pacer {
    fn ema(old: Option<Duration>, sample: Duration) -> Duration {
        old.map_or(sample, |o| (o * 7 + sample) / 8)
    }
    pub(crate) fn source(&mut self, interval: Duration) {
        self.period = if (Duration::from_millis(5)..=Duration::from_millis(100)).contains(&interval)
        {
            Some(Self::ema(self.period, interval))
        } else {
            None
        };
    }
    pub(crate) fn gpu(&mut self, duration: Duration, measured: Duration) {
        if self
            .gpu_last
            .is_some_and(|last| last.elapsed() > Duration::from_secs(1))
        {
            self.gpu_samples = [Duration::ZERO; 8];
            self.gpu_times = [Duration::ZERO; 8];
            self.gpu_pos = 0;
            self.gpu_wall = None;
            self.gpu_time = None;
        }
        self.gpu_wall = Some(Self::ema(self.gpu_wall, duration));
        self.gpu_time = Some(Self::ema(self.gpu_time, measured));
        self.gpu_samples[self.gpu_pos % 8] = duration;
        self.gpu_times[self.gpu_pos % 8] = measured;
        self.gpu_pos = self.gpu_pos.wrapping_add(1);
        self.gpu_last = Some(Instant::now());
    }
    pub(crate) fn measured_costs(&self, copies: usize) -> Option<(Duration, Duration, Duration)> {
        if self.gpu_last?.elapsed() > Duration::from_secs(1) {
            return None;
        }
        let wall = *self.gpu_samples.iter().max()?;
        let gpu = *self.gpu_times.iter().max()?;
        if wall.is_zero() || gpu.is_zero() {
            return None;
        }
        let copy = *self.copy_samples.iter().max()?;
        if copy.is_zero() {
            return None;
        }
        let tail = copy * copies.clamp(1, 4) as u32 + Duration::from_millis(1);
        let total = wall + tail;
        Some((total, gpu, total.checked_sub(gpu)?))
    }
    pub(crate) fn measured_period(&self) -> Option<Duration> {
        self.period
    }
    pub(crate) fn copied(&mut self, duration: Duration) {
        self.copy = Some(Self::ema(self.copy, duration));
        self.copy_samples[self.copy_pos % 8] = duration;
        self.copy_pos = self.copy_pos.wrapping_add(1);
    }
    pub(crate) fn sampled(&mut self, duration: Duration) {
        self.capture = Some(Self::ema(self.capture, duration));
        #[cfg(feature = "async-x2-experimental")]
        {
            self.capture_samples[self.capture_pos % 8] = duration;
            self.capture_pos = self.capture_pos.wrapping_add(1);
        }
    }
    #[cfg(feature = "async-x2-experimental")]
    pub(crate) fn copy_worst(&self) -> Option<Duration> {
        self.copy_samples.iter().copied().max().filter(|d| !d.is_zero())
    }
    #[cfg(feature = "async-x2-experimental")]
    pub(crate) fn capture_worst(&self) -> Option<Duration> {
        self.capture_samples.iter().copied().max().filter(|d| !d.is_zero())
    }
    pub(crate) fn period(&self) -> Duration {
        self.period.unwrap_or(Duration::ZERO)
    }
    pub(crate) fn budget(&self, elapsed: Duration) -> Option<Duration> {
        let period = self.period?;
        let copies = self.copy.unwrap_or(Duration::from_millis(1)) * 2;
        Some(period.saturating_sub(elapsed + copies + Duration::from_millis(1)))
    }
    pub(crate) fn can_dispatch(&self, elapsed: Duration) -> bool {
        self.budget(elapsed).is_none_or(|b| {
            !b.is_zero()
                && (self
                    .gpu_last
                    .is_none_or(|last| last.elapsed() > Duration::from_secs(1))
                    || self.gpu_wall.is_none_or(|cost| cost <= b))
        })
    }
    pub(crate) fn can_show_generated(&self, elapsed: Duration) -> bool {
        self.budget(elapsed).is_none_or(|b| !b.is_zero())
    }
    pub(crate) fn wait_after_generated(&self, elapsed: Duration, upload: Duration) -> Duration {
        let gap = (self.period() / 2).min(Duration::from_millis(20));
        gap.saturating_sub(upload).min(
            self.period()
                .saturating_sub(elapsed + self.copy.unwrap_or(upload) + Duration::from_millis(1)),
        )
    }
    /// Poll near expected next source, avoiding a full X11 read every 2ms
    /// immediately after a known distinct frame. Never idle >12ms while active.
    pub(crate) fn poll_delay(&self, elapsed: Duration, duplicate: bool) -> Duration {
        if elapsed >= Duration::from_millis(100) {
            return Duration::from_millis(12);
        }
        let period = self.period.unwrap_or(Duration::from_millis(16));
        let lead = self
            .capture
            .unwrap_or(Duration::from_millis(2))
            .min(period / 2)
            + Duration::from_millis(1);
        let expected = period.saturating_sub(elapsed + lead);
        if !expected.is_zero() {
            expected.min(Duration::from_millis(12))
        } else if duplicate {
            (period / 6).clamp(Duration::from_millis(1), Duration::from_millis(5))
        } else {
            Duration::ZERO
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    #[test]
    fn pinned_or_opened_backend_never_enables_drm_context() {
        let key = frost_vulkan_demo::adapters::DeviceKey {
            device_uuid: [1; 16],
            driver_uuid: [2; 16],
        };
        assert!(drm_context_allowed(&Stats::default()));
        for stats in [
            Stats { requested_gpu: Some(key), ..Stats::default() },
            Stats { fg_device: Some(key), ..Stats::default() },
            Stats { scaling_device: Some(key), ..Stats::default() },
        ] {
            assert!(!drm_context_allowed(&stats));
        }
    }
    #[test]
    fn drm_load_never_fills_missing_actual_admission_counter() {
        let path = std::env::temp_dir().join(format!("frost-diag-context-{}", std::process::id()));
        std::fs::write(&path, "73").unwrap();
        let stats = Stats::default();
        let mut diag = Diagnostics {
            enabled: true,
            mode: "test",
            epoch: 0,
            began: Instant::now(),
            counters: Counters::default(),
            stages: [StageTiming::default(); STAGES],
            cached: None,
            busy: None,
            amd_drm_busy_path: Some(path.clone()),
        };
        let report = diag.sample(&stats, true).unwrap();
        assert_eq!(report.gpu_busy_percent, None);
        assert_eq!(report.amd_drm_busy_percent, Some(73));
        diag.busy(Some(0));
        let report = diag.sample(&stats, true).unwrap();
        assert_eq!(report.gpu_busy_percent, Some(0));
        assert_eq!(report.amd_drm_busy_percent, Some(73));
        diag.busy(Some(101));
        let report = diag.sample(&stats, true).unwrap();
        assert_eq!(report.gpu_busy_percent, None);
        assert_eq!(report.amd_drm_busy_percent, Some(73));
        diag.amd_drm_busy_path = None;
        let report = diag.sample(&stats, true).unwrap();
        assert_eq!(report.gpu_busy_percent, None);
        assert_eq!(report.amd_drm_busy_percent, None);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn source_budget_drops_generation_not_original() {
        let mut p = Pacer::default();
        p.source(ms(33));
        p.copied(ms(4));
        p.gpu(ms(25), ms(20));
        assert!(!p.can_dispatch(ms(2)));
        assert!(p.can_show_generated(ms(10)));
        assert!(!p.can_show_generated(ms(28)));
        assert_eq!(p.wait_after_generated(ms(31), ms(4)), Duration::ZERO);
        assert!(p.poll_delay(ms(2), false) <= ms(12));
        assert!(p.poll_delay(ms(33), true) <= ms(5));
    }
}
