//! Opt-in live admission. It never interprets aggregate GPU utilization as
//! per-process headroom or treats submitted/display-proxy FPS as physical.
use crate::gpu::{ConfidenceBatch, InterpolationOptions, SkipReason};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveBudgetMode {
    ConserveSource,
    MaximizeDelivered,
    /// Explicit policy only; no device admission or UI path enables it yet.
    MaximizeDeliveredWithoutCounter,
}

/// Missing utilization is not zero utilization, and neither is a bad reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusySample {
    Measured(u32),
    Unavailable,
}

#[derive(Clone, Copy, Debug)]
pub struct LiveBudgetConfig {
    pub mode: LiveBudgetMode,
    pub soft_busy_percent: u8,
    /// Used ONLY by ConserveSource. MaximizeDelivered does not gate on load.
    pub hard_busy_percent: u8,
    pub recover_busy_percent: u8,
    pub recovery_samples: u8,
    pub minimum_source_fps: u16,
    pub gpu_share_percent: u8,
    /// Maximum pending *render batches*, not scheduled output slots.
    pub max_backlog: usize,
    pub safety_margin: Duration,
    pub maximum_latency_p95: Duration,
    pub minimum_gain_percent: u8,
    /// Sparse calibration when either baseline or cost is missing.
    pub calibration_frames: u16,
    /// Bounded trial while comparable processed delivery has not been measured.
    pub trial_frames: u16,
    /// Eligible source attempts suppressed before another bounded trial.
    pub retry_gap: u16,
}
impl Default for LiveBudgetConfig {
    fn default() -> Self {
        Self::conservative()
    }
}
impl LiveBudgetConfig {
    pub fn conservative() -> Self {
        Self {
            mode: LiveBudgetMode::ConserveSource,
            soft_busy_percent: 50,
            hard_busy_percent: 85,
            recover_busy_percent: 65,
            recovery_samples: 2,
            minimum_source_fps: 20,
            gpu_share_percent: 40,
            max_backlog: 2,
            safety_margin: Duration::from_millis(1),
            maximum_latency_p95: Duration::from_millis(80),
            minimum_gain_percent: 5,
            calibration_frames: 1,
            trial_frames: 32,
            retry_gap: 24,
        }
    }
    pub fn maximize_delivered() -> Self {
        // Explicit opt-in: prioritize verified improved output over preserving
        // a particular base FPS. Deadline/inflight/latency still bound work.
        Self {
            mode: LiveBudgetMode::MaximizeDelivered,
            gpu_share_percent: 90,
            ..Self::conservative()
        }
    }
    /// Experimental policy seam only. Caller must supply the latency limit
    /// appropriate to the target cadence; this does not enable any GPU path.
    pub fn maximize_delivered_without_counter(maximum_latency_p95: Duration) -> Self {
        Self {
            mode: LiveBudgetMode::MaximizeDeliveredWithoutCounter,
            max_backlog: 1,
            minimum_gain_percent: 20,
            maximum_latency_p95,
            trial_frames: 120,
            ..Self::maximize_delivered()
        }
    }

    fn validate(self) -> Result<(), &'static str> {
        if self.soft_busy_percent == 0
            || self.soft_busy_percent > self.recover_busy_percent
            || self.recover_busy_percent >= self.hard_busy_percent
            || self.hard_busy_percent > 90
            || self.recovery_samples == 0
            || self.minimum_source_fps == 0
            || self.minimum_source_fps > 240
            || !(1..=100).contains(&self.gpu_share_percent)
            || !(1..=8).contains(&self.max_backlog)
            || self.safety_margin > Duration::from_millis(10)
            || self.maximum_latency_p95.is_zero()
            || self.maximum_latency_p95 > Duration::from_millis(500)
            || !(1..=100).contains(&self.minimum_gain_percent)
            || !(1..=4).contains(&self.calibration_frames)
            || !(1..=120).contains(&self.trial_frames)
            || !(1..=240).contains(&self.retry_gap)
            || (self.mode == LiveBudgetMode::MaximizeDeliveredWithoutCounter
                && (self.max_backlog != 1 || self.minimum_gain_percent < 20))
        {
            return Err("invalid live budget configuration");
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug)]
pub struct CostEstimate {
    /// Conservative measured batch total incl. upload/compute/readback.
    pub total: Duration,
    pub gpu: Duration,
    /// Conservative measured or total-minus-GPU reserve for tail/readback.
    pub tail: Duration,
}
impl CostEstimate {
    fn valid(self) -> bool {
        !self.gpu.is_zero()
            && !self.total.is_zero()
            && self
                .gpu
                .checked_add(self.tail)
                .is_some_and(|sum| sum <= self.total)
            && self.total <= Duration::from_millis(250)
    }
    fn calibration() -> Self {
        Self {
            total: Duration::from_millis(12),
            gpu: Duration::from_millis(6),
            tail: Duration::from_millis(4),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryMetric {
    /// X11 drawable updates/copies accepted by the server, not physical scan-out.
    SuccessfulCopies,
    /// Compositor-confirmed content commits; never mixed with copy evidence.
    CompositorConfirmed,
}
#[derive(Clone, Copy, Debug)]
pub struct DeliveryRate {
    /// Unique increasing ID of the measured sample/window, not source frame ID.
    pub serial: u64,
    pub fps: f64,
    pub window: Duration,
    pub metric: DeliveryMetric,
    /// Current capture-to-delivery p95 in the SAME metric's clock/domain.
    /// Baseline does not need latency. Missing processed latency is unverified.
    pub latency_p95: Option<Duration>,
}
impl DeliveryRate {
    fn valid(self) -> bool {
        self.fps.is_finite()
            && (0.0..=1000.0).contains(&self.fps)
            && self.window >= Duration::from_millis(250)
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct DeliveryEvidence {
    /// Untreated original-only delivery measurement (same metric/window scope).
    pub baseline: Option<DeliveryRate>,
    /// Actual current delivered originals+intermediates, never predicted FPS.
    pub processed: Option<DeliveryRate>,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct BudgetInputs {
    /// Time between real captured source frames, not generated/copied FPS.
    pub source_period: Option<Duration>,
    pub estimated: Option<CostEstimate>,
    pub backlog: usize,
    pub delivery: DeliveryEvidence,
}
#[derive(Clone, Copy, Debug)]
pub struct LiveBudgetRequest {
    /// Earliest outstanding intended slot deadline in local monotonic clock.
    pub deadline: Instant,
    pub inputs: BudgetInputs,
    pub options: InterpolationOptions,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BudgetAdvice {
    #[default]
    Keep,
    ReduceFlowOrInternalResolution,
    PassthroughUntilRecovery,
    NeedMeasurements,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct LiveBudgetReport {
    pub busy_percent: Option<u32>,
    pub reason: Option<SkipReason>,
    pub advice: BudgetAdvice,
    pub wall: Duration,
    /// Present only if timestamp-query results were actually read.
    pub gpu_time: Option<Duration>,
    pub dispatched: bool,
    pub completed: bool,
    pub calibrating: bool,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Approval {
    cost: CostEstimate,
    margin: u128,
    slack: Duration,
}
impl Approval {
    fn need(self, stage: Stage) -> u128 {
        let d = match stage {
            Stage::Prepare => self.cost.total,
            Stage::Dispatch => self.cost.gpu.saturating_add(self.cost.tail),
        };
        d.as_nanos() * self.margin / 100 + self.slack.as_nanos()
    }
    pub(crate) fn fence_wait(self, remaining: Duration) -> Duration {
        remaining
            .saturating_sub(self.cost.tail)
            .saturating_sub(self.slack)
    }
}
#[derive(Clone, Copy)]
enum Stage {
    Prepare,
    Dispatch,
}

pub struct LiveBudgetPolicy {
    config: LiveBudgetConfig,
    hard_latched: bool,
    recovered: u8,
    trial_used: u16,
    cooldown: u16,
    last_bad: Option<(u64, u64, SkipReason)>,
    last_good: Option<(u64, u64)>,
    good_reuses: u16,
    overrun_cooldown: u8,
    report: LiveBudgetReport,
}
impl LiveBudgetPolicy {
    pub fn new(config: LiveBudgetConfig) -> Result<Self, &'static str> {
        config.validate()?;
        Ok(Self {
            config,
            hard_latched: false,
            recovered: 0,
            trial_used: 0,
            cooldown: 0,
            last_bad: None,
            last_good: None,
            good_reuses: 0,
            overrun_cooldown: 0,
            report: LiveBudgetReport::default(),
        })
    }
    pub fn report(&self) -> LiveBudgetReport {
        self.report
    }
    /// The GPU opening and explicit policy must both opt in. Legacy
    /// openings never treat a missing counter as permission to dispatch.
    pub(crate) fn allows_unavailable_counter(&self) -> bool {
        self.config.mode == LiveBudgetMode::MaximizeDeliveredWithoutCounter
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.config).expect("validated config");
    }
    pub(crate) fn start_call(&mut self) {
        self.report = LiveBudgetReport::default();
    }
    pub(crate) fn busy(&mut self, busy: u32) {
        self.report.busy_percent = Some(busy);
    }
    /// A failed authoritative sample is not a reading. In particular do not
    /// retain a stale prepare-stage percentage after recheck read failure.
    pub(crate) fn counter_failed(&mut self) -> SkipReason {
        self.report.busy_percent = None;
        self.reject(SkipReason::BudgetUnavailable)
    }

    pub(crate) fn reject(&mut self, reason: SkipReason) -> SkipReason {
        self.report.reason = Some(reason);
        self.report.advice = match reason {
            SkipReason::DeviceBusy | SkipReason::SourceRate => {
                BudgetAdvice::PassthroughUntilRecovery
            }
            SkipReason::Deadline
            | SkipReason::Backlog
            | SkipReason::NoNetGain
            | SkipReason::LatencyBudget => BudgetAdvice::ReduceFlowOrInternalResolution,
            SkipReason::BudgetUnavailable => BudgetAdvice::NeedMeasurements,
            _ => BudgetAdvice::Keep,
        };
        reason
    }
    pub(crate) fn dispatched(&mut self) {
        self.report.dispatched = true;
    }
    pub(crate) fn completed(&mut self, gpu_ms: Option<f64>) {
        self.report.completed = true;
        self.report.gpu_time = gpu_ms
            .filter(|ms| ms.is_finite() && (0.0..=10000.0).contains(ms))
            .map(|ms| Duration::from_secs_f64(ms / 1000.0));
    }
    pub(crate) fn overrun(&mut self) {
        self.overrun_cooldown = self.config.recovery_samples;
        self.reject(SkipReason::Deadline);
    }
    pub(crate) fn finish(&mut self, wall: Duration, batch: Option<&ConfidenceBatch>) {
        self.report.wall = wall;
        if self.report.reason.is_none() {
            if let Some(reason) = batch.and_then(|b| b.slots.iter().find_map(|s| s.skip_reason)) {
                self.reject(reason);
            }
        }
    }
    fn load(&mut self, busy: u32, stage: Stage) -> Result<(), SkipReason> {
        if busy > 100 {
            self.report.busy_percent = None;
            return Err(self.reject(SkipReason::BudgetUnavailable));
        }
        self.busy(busy);
        if self.config.mode != LiveBudgetMode::ConserveSource {
            return Ok(());
        }
        if busy >= u32::from(self.config.hard_busy_percent) {
            self.hard_latched = true;
            self.recovered = 0;
            return Err(self.reject(SkipReason::DeviceBusy));
        }
        if self.hard_latched {
            if matches!(stage, Stage::Prepare) {
                if busy <= u32::from(self.config.recover_busy_percent) {
                    self.recovered = self.recovered.saturating_add(1);
                } else {
                    self.recovered = 0;
                }
                if self.recovered >= self.config.recovery_samples {
                    self.hard_latched = false;
                }
            }
            if self.hard_latched {
                return Err(self.reject(SkipReason::DeviceBusy));
            }
        }
        Ok(())
    }
    /// Unknown utilization increases the margin, never the reported load.
    /// Keep a single source of margin logic for prepare and dispatch.
    fn load_margin(&mut self, sample: BusySample, stage: Stage) -> Result<u128, SkipReason> {
        let busy = match sample {
            BusySample::Measured(busy) => busy,
            BusySample::Unavailable => {
                self.report.busy_percent = None;
                return if self.config.mode == LiveBudgetMode::MaximizeDeliveredWithoutCounter {
                    Ok(125)
                } else {
                    Err(self.reject(SkipReason::BudgetUnavailable))
                };
            }
        };
        self.load(busy, stage)?;
        let margin = if self.config.mode != LiveBudgetMode::ConserveSource {
            if busy >= 90 {
                110
            } else {
                100
            }
        } else if busy >= 75 {
            150
        } else if busy >= u32::from(self.config.soft_busy_percent) {
            125
        } else {
            100
        };
        Ok(margin)
    }

    fn approval(
        &mut self,
        margin: u128,
        remaining: Duration,
        inputs: BudgetInputs,
    ) -> Result<Approval, SkipReason> {
        if inputs.backlog >= self.config.max_backlog {
            return Err(self.reject(SkipReason::Backlog));
        }
        let Some(period) = inputs.source_period.filter(|p| !p.is_zero()) else {
            return Err(self.reject(SkipReason::BudgetUnavailable));
        };
        if period.as_nanos() * u128::from(self.config.minimum_source_fps) > 1_000_000_000 {
            return Err(self.reject(SkipReason::SourceRate));
        }
        let cost = match inputs.estimated {
            Some(cost) if cost.valid() => cost,
            Some(_) => return Err(self.reject(SkipReason::BudgetUnavailable)),
            None if self.config.mode != LiveBudgetMode::ConserveSource => {
                CostEstimate::calibration()
            }
            None => return Err(self.reject(SkipReason::BudgetUnavailable)),
        };
        let approved = Approval {
            cost,
            margin,
            slack: self.config.safety_margin,
        };
        if cost.gpu.as_nanos() * margin
            > period.as_nanos() * u128::from(self.config.gpu_share_percent)
            || approved.need(Stage::Prepare) > remaining.as_nanos()
        {
            return Err(self.reject(SkipReason::Deadline));
        }
        Ok(approved)
    }
    fn evidence(&mut self, inputs: BudgetInputs) -> Result<(), SkipReason> {
        if self.config.mode == LiveBudgetMode::ConserveSource {
            return Ok(());
        }
        let baseline = inputs
            .delivery
            .baseline
            .filter(|r| r.valid() && r.fps > 0.0);
        let observed = inputs.delivery.processed.filter(|r| r.valid());
        let comparable = baseline.zip(observed).filter(|(a, b)| a.metric == b.metric);
        if let Some((base, out)) = comparable {
            let expected = base.fps * (1.0 + f64::from(self.config.minimum_gain_percent) / 100.0);
            let bad = if out
                .latency_p95
                .is_some_and(|latency| latency > self.config.maximum_latency_p95)
            {
                Some(SkipReason::LatencyBudget)
            } else if out.fps < expected {
                Some(SkipReason::NoNetGain)
            } else {
                None
            };
            if let Some(reason) = bad {
                self.last_good = None;
                self.good_reuses = 0;
                let key = (base.serial, out.serial, reason);
                if self.last_bad != Some(key) {
                    // A fresh bad sample may stop an actual trial, but samples
                    // from an already-suppressed stream must not endlessly
                    // extend cooldown and prevent any future probe.
                    if self.last_bad.is_none() || self.trial_used > 0 {
                        self.cooldown = self.config.retry_gap;
                        self.trial_used = 0;
                    }
                    self.last_bad = Some(key);
                }
            } else if out.latency_p95.is_some() && inputs.estimated.is_some() {
                let key = (base.serial, out.serial);
                if self.last_good != Some(key) {
                    self.last_good = Some(key);
                    self.good_reuses = 0;
                }
                // Expire old good evidence if the measurement cadence stops.
                // At most twice the measured window's source attempts (16..240).
                let period = inputs.source_period.expect("validated before evidence");
                let max_reuses =
                    (2 * out.window.as_nanos() / period.as_nanos()).clamp(16, 240) as u16;
                if self.good_reuses < max_reuses {
                    self.good_reuses += 1;
                    self.last_bad = None;
                    self.cooldown = 0;
                    self.trial_used = 0;
                    return Ok(());
                }
            }
        }
        // Unknown/low-confidence delivery or missing costs permits bounded
        // calibration only. On a new bad observation pause before re-probing.
        let cooldown_reason = self
            .last_bad
            .map_or(SkipReason::BudgetUnavailable, |(_, _, reason)| reason);
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return Err(self.reject(cooldown_reason));
        }
        let limit = if baseline.is_none() || inputs.estimated.is_none() {
            self.config.calibration_frames
        } else {
            self.config.trial_frames
        };
        if self.trial_used >= limit {
            self.trial_used = 0;
            self.cooldown = self.config.retry_gap.saturating_sub(1);
            return Err(self.reject(cooldown_reason));
        }
        self.trial_used += 1;
        self.report.calibrating = true;
        Ok(())
    }
    pub(crate) fn begin(
        &mut self,
        busy: u32,
        remaining: Duration,
        inputs: BudgetInputs,
    ) -> Result<Approval, SkipReason> {
        self.begin_sample(BusySample::Measured(busy), remaining, inputs)
    }

    /// The caller must distinguish unavailable from malformed/untrusted data.
    /// Kept separate from the existing numeric API until opening is verified.
    pub(crate) fn begin_sample(
        &mut self,
        sample: BusySample,
        remaining: Duration,
        inputs: BudgetInputs,
    ) -> Result<Approval, SkipReason> {
        let margin = self.load_margin(sample, Stage::Prepare)?;
        let approval = self.approval(margin, remaining, inputs)?;
        if self.overrun_cooldown > 0 {
            self.overrun_cooldown -= 1;
            return Err(self.reject(SkipReason::Deadline));
        }
        self.evidence(inputs)?;
        Ok(approval)
    }
    pub(crate) fn recheck(
        &mut self,
        busy: u32,
        remaining: Duration,
        approved: Approval,
    ) -> Result<Approval, SkipReason> {
        self.recheck_sample(BusySample::Measured(busy), remaining, approved)
    }

    pub(crate) fn recheck_sample(
        &mut self,
        sample: BusySample,
        remaining: Duration,
        mut approved: Approval,
    ) -> Result<Approval, SkipReason> {
        let margin = self.load_margin(sample, Stage::Dispatch)?;
        // Never reduce the already reserved margin, including after a
        // missing sample is followed by a valid measurement.
        approved.margin = approved.margin.max(margin);
        if approved.need(Stage::Dispatch) > remaining.as_nanos() {
            return Err(self.reject(SkipReason::Deadline));
        }
        Ok(approved)
    }
}

/// A final CPU-side guard for a generated output prepared off the owner
/// thread. It cannot stop a copy already submitted or guarantee the cost
/// estimate, but rejects stale work BEFORE the application touches the window.
/// Deadlines represent latest acceptable completion times, not start targets.
#[derive(Clone, Copy, Debug)]
pub struct UsefulOutput {
    pub epoch: u64,
    pub size: (usize, usize),
    pub slot_deadline: Instant,
    pub next_original_deadline: Instant,
    pub generated_copy_cost: Option<Duration>,
    pub original_copy_cost: Option<Duration>,
    pub safety_margin: Duration,
}
#[derive(Clone, Copy, Debug)]
pub struct CurrentOutput {
    pub epoch: u64,
    pub size: (usize, usize),
    pub cancelled: bool,
    /// A due original must be handled before any generated output, regardless
    /// of how much GPU work was invested in the intermediate.
    pub original_ready: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputRejection {
    StaleEpoch,
    Resized,
    Cancelled,
    OriginalReady,
    UnknownCopyCost,
    Deadline,
}
impl UsefulOutput {
    /// Latest point at which the generated copy can begin while reserving the
    /// measured cost of the next original and the safety margin. Missing costs
    /// or underflow explicitly reject instead of assuming zero.
    pub fn latest_copy_start(self) -> Result<Instant, OutputRejection> {
        let generated = self
            .generated_copy_cost
            .ok_or(OutputRejection::UnknownCopyCost)?;
        let original = self
            .original_copy_cost
            .ok_or(OutputRejection::UnknownCopyCost)?;
        let reserve = original
            .checked_add(self.safety_margin)
            .ok_or(OutputRejection::Deadline)?;
        let before_original = self
            .next_original_deadline
            .checked_sub(reserve)
            .ok_or(OutputRejection::Deadline)?;
        self.slot_deadline
            .min(before_original)
            .checked_sub(generated)
            .ok_or(OutputRejection::Deadline)
    }
    pub fn permit(self, current: CurrentOutput, now: Instant) -> Result<(), OutputRejection> {
        if current.cancelled {
            return Err(OutputRejection::Cancelled);
        }
        if current.epoch != self.epoch {
            return Err(OutputRejection::StaleEpoch);
        }
        if current.size != self.size {
            return Err(OutputRejection::Resized);
        }
        if current.original_ready {
            return Err(OutputRejection::OriginalReady);
        }
        if now >= self.latest_copy_start()? {
            return Err(OutputRejection::Deadline);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn rate(serial: u64, fps: f64, latency: Option<u64>) -> DeliveryRate {
        DeliveryRate {
            serial,
            fps,
            window: ms(1000),
            metric: DeliveryMetric::SuccessfulCopies,
            latency_p95: latency.map(ms),
        }
    }
    fn measured() -> BudgetInputs {
        BudgetInputs {
            source_period: Some(ms(25)),
            estimated: Some(CostEstimate {
                total: ms(8),
                gpu: ms(4),
                tail: ms(2),
            }),
            backlog: 0,
            delivery: DeliveryEvidence::default(),
        }
    }
    #[test]
    fn conservative_load_hysteresis_admits_soft_boundary_when_budget_fits() {
        let mut policy = LiveBudgetPolicy::new(LiveBudgetConfig::conservative()).unwrap();
        let input = measured();
        assert!(policy.begin(40, ms(20), input).is_ok());
        assert!(policy.begin(50, ms(20), input).is_ok());
        assert!(matches!(
            policy.begin(90, ms(20), input),
            Err(SkipReason::DeviceBusy)
        ));
        assert!(matches!(
            policy.begin(95, ms(20), input),
            Err(SkipReason::DeviceBusy)
        ));
        assert!(matches!(
            policy.begin(70, ms(20), input),
            Err(SkipReason::DeviceBusy)
        ));
        assert!(matches!(
            policy.begin(40, ms(20), input),
            Err(SkipReason::DeviceBusy)
        ));
        assert!(policy.begin(40, ms(20), input).is_ok());
        let approval = policy.begin(50, ms(20), input).unwrap();
        // Pressure can change between preparation and submit, without queueing.
        assert!(matches!(
            policy.recheck(90, ms(20), approval),
            Err(SkipReason::DeviceBusy)
        ));
    }
    #[test]
    fn maximize_delivered_accepts_99_percent_and_measured_base40_from_baseline50() {
        let mut policy = LiveBudgetPolicy::new(LiveBudgetConfig::maximize_delivered()).unwrap();
        // Untreated 50 FPS, measured current 40 FPS source and 80 delivered.
        let mut input = measured();
        input.delivery = DeliveryEvidence {
            baseline: Some(rate(1, 50.0, None)),
            processed: Some(rate(2, 80.0, Some(45))),
        };
        for load in [40, 50, 90, 95, 99, 100] {
            let approval = policy.begin(load, ms(20), input).unwrap();
            assert!(policy.recheck(load, ms(15), approval).is_ok());
            assert_eq!(policy.report().busy_percent, Some(load));
        }
        // Adaptive target drives successful delivery near 100, never counted
        // merely from factor; require actual measured delivered rate here.
        input.delivery.processed = Some(rate(3, 100.0, Some(60)));
        assert!(policy.begin(99, ms(20), input).is_ok());
        // Same utilization does not override actual deadline failure.
        assert!(matches!(
            policy.begin(99, ms(5), input),
            Err(SkipReason::Deadline)
        ));
    }
    #[test]
    fn maximize_no_gain_and_excess_latency_back_off_without_starvation() {
        let mut config = LiveBudgetConfig::maximize_delivered();
        config.retry_gap = 3;
        config.trial_frames = 2;
        let mut policy = LiveBudgetPolicy::new(config).unwrap();
        let mut input = measured();
        input.delivery = DeliveryEvidence {
            baseline: Some(rate(1, 50.0, None)),
            processed: Some(rate(2, 48.0, Some(45))),
        };
        for serial in 2..5 {
            input.delivery.processed = Some(rate(serial, 48.0, Some(45)));
            assert!(matches!(
                policy.begin(99, ms(20), input),
                Err(SkipReason::NoNetGain)
            ));
        }
        // Fresh bad samples during suppression do not endlessly move cooldown.
        input.delivery.processed = Some(rate(5, 48.0, Some(45)));
        assert!(policy.begin(99, ms(20), input).is_ok());
        assert!(policy.report().calibrating);
        input.delivery.processed = Some(rate(6, 80.0, Some(100)));
        assert!(matches!(
            policy.begin(99, ms(20), input),
            Err(SkipReason::LatencyBudget)
        ));
        input.delivery.processed = Some(rate(7, 80.0, Some(40)));
        policy.start_call();
        assert!(policy.begin(99, ms(20), input).is_ok());
        assert!(!policy.report().calibrating);
    }
    #[test]
    fn unknown_cost_and_baseline_probe_bounded_and_stale_good_expires() {
        let mut config = LiveBudgetConfig::maximize_delivered();
        config.retry_gap = 2;
        config.calibration_frames = 1;
        let mut p = LiveBudgetPolicy::new(config).unwrap();
        let mut input = measured();
        input.estimated = None;
        assert!(matches!(
            p.begin(99, ms(4), input),
            Err(SkipReason::Deadline)
        ));
        p.start_call();
        assert!(p.begin(99, ms(20), input).is_ok());
        assert!(p.report().calibrating);
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::BudgetUnavailable)
        ));
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::BudgetUnavailable)
        ));
        assert!(p.begin(99, ms(20), input).is_ok());
        input = measured();
        input.delivery = DeliveryEvidence {
            baseline: Some(rate(1, 50.0, None)),
            processed: Some(rate(2, 80.0, Some(50))),
        };
        // 1s window / 25ms source => allow at most 80 uses of the same good sample.
        for _ in 0..80 {
            p.start_call();
            assert!(p.begin(99, ms(20), input).is_ok());
            assert!(!p.report().calibrating);
        }
        p.start_call();
        assert!(p.begin(99, ms(20), input).is_ok());
        assert!(p.report().calibrating);
        // Different measurement domains cannot silently become net-gain proof.
        input.delivery.processed.as_mut().unwrap().metric = DeliveryMetric::CompositorConfirmed;
        p.start_call();
        assert!(p.begin(99, ms(20), input).is_ok());
        assert!(p.report().calibrating);
    }
    #[test]
    fn backlog_source_rate_missing_measurements_and_fence_reserve() {
        let mut p = LiveBudgetPolicy::new(LiveBudgetConfig::maximize_delivered()).unwrap();
        let mut input = measured();
        input.backlog = 2;
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::Backlog)
        ));
        input.backlog = 0;
        input.source_period = Some(ms(70));
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::SourceRate)
        ));
        input.source_period = None;
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::BudgetUnavailable)
        ));
        input = measured();
        input.delivery = DeliveryEvidence {
            baseline: Some(rate(1, 50.0, None)),
            processed: Some(rate(2, 80.0, Some(40))),
        };
        let approved = p.begin(99, ms(20), input).unwrap();
        assert_eq!(approved.fence_wait(ms(9)), ms(6));
        assert!(matches!(
            p.recheck(99, ms(4), approved),
            Err(SkipReason::Deadline)
        ));
        p.overrun();
        for _ in 0..2 {
            assert!(matches!(
                p.begin(99, ms(20), input),
                Err(SkipReason::Deadline)
            ));
        }
        assert!(p.begin(99, ms(20), input).is_ok());
        input.estimated = Some(CostEstimate {
            total: ms(4),
            gpu: ms(4),
            tail: ms(2),
        });
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::BudgetUnavailable)
        ));
    }
    #[test]
    fn missing_busy_is_only_permitted_by_explicit_policy() {
        for config in [
            LiveBudgetConfig::conservative(),
            LiveBudgetConfig::maximize_delivered(),
        ] {
            let mut p = LiveBudgetPolicy::new(config).unwrap();
            assert!(matches!(
                p.begin_sample(BusySample::Unavailable, ms(20), measured()),
                Err(SkipReason::BudgetUnavailable)
            ));
            assert_eq!(p.report().busy_percent, None);
            p.start_call();
            let a = p.begin(30, ms(20), measured()).unwrap();
            assert!(matches!(
                p.recheck_sample(BusySample::Unavailable, ms(20), a),
                Err(SkipReason::BudgetUnavailable)
            ));
            assert_eq!(p.report().busy_percent, None);
        }

        let mut p =
            LiveBudgetPolicy::new(LiveBudgetConfig::maximize_delivered_without_counter(ms(34)))
                .unwrap();
        let a = p
            .begin_sample(BusySample::Unavailable, ms(20), measured())
            .unwrap();
        assert_eq!(a.margin, 125);
        assert!(p.report().calibrating);
        assert_eq!(p.report().busy_percent, None);
        let b = p
            .recheck_sample(BusySample::Measured(5), ms(20), a)
            .unwrap();
        assert_eq!(b.margin, 125);
        assert_eq!(p.report().busy_percent, Some(5));
        assert!(p.recheck_sample(BusySample::Unavailable, ms(20), b).is_ok());
        assert_eq!(p.report().busy_percent, None);
        assert!(matches!(
            p.recheck_sample(BusySample::Measured(101), ms(20), b),
            Err(SkipReason::BudgetUnavailable)
        ));
        assert_eq!(p.report().busy_percent, None);
        p.start_call();
        assert!(matches!(
            p.begin(101, ms(20), measured()),
            Err(SkipReason::BudgetUnavailable)
        ));
        assert_eq!(p.report().busy_percent, None);
    }

    #[test]
    fn failed_authoritative_counter_clears_previous_sample() {
        let mut p = LiveBudgetPolicy::new(
            LiveBudgetConfig::maximize_delivered_without_counter(ms(34)),
        ).unwrap();
        assert!(p.allows_unavailable_counter());
        assert!(!LiveBudgetPolicy::new(LiveBudgetConfig::maximize_delivered())
            .unwrap().allows_unavailable_counter());
        assert!(p.begin(45, ms(20), measured()).is_ok());
        assert_eq!(p.report().busy_percent, Some(45));
        assert_eq!(p.counter_failed(), SkipReason::BudgetUnavailable);
        assert_eq!(p.report().busy_percent, None);
    }

    #[test]
    fn unknown_busy_retains_all_budget_guards() {
        let mut config = LiveBudgetConfig::maximize_delivered_without_counter(ms(34));
        config.max_backlog = 2;
        assert!(LiveBudgetPolicy::new(config).is_err());
        config.max_backlog = 1;
        config.minimum_gain_percent = 19;
        assert!(LiveBudgetPolicy::new(config).is_err());
        config.minimum_gain_percent = 20;
        let mut p = LiveBudgetPolicy::new(config).unwrap();
        let mut input = measured();
        input.backlog = 1;
        assert!(matches!(
            p.begin_sample(BusySample::Unavailable, ms(20), input),
            Err(SkipReason::Backlog)
        ));
        input.backlog = 0;
        input.source_period = Some(ms(70));
        assert!(matches!(
            p.begin_sample(BusySample::Unavailable, ms(20), input),
            Err(SkipReason::SourceRate)
        ));
        input = measured();
        assert!(matches!(
            p.begin_sample(BusySample::Unavailable, ms(10), input),
            Err(SkipReason::Deadline)
        ));
        let a = p
            .begin_sample(BusySample::Unavailable, ms(20), input)
            .unwrap();
        assert!(matches!(
            p.recheck_sample(BusySample::Unavailable, ms(8), a),
            Err(SkipReason::Deadline)
        ));
        p.reset();
        input.delivery = DeliveryEvidence {
            baseline: Some(rate(1, 50.0, None)),
            processed: Some(rate(2, 59.0, Some(30))),
        };
        assert!(matches!(
            p.begin_sample(BusySample::Unavailable, ms(20), input),
            Err(SkipReason::NoNetGain)
        ));
        p.reset();
        input.delivery.processed = Some(rate(3, 80.0, Some(35)));
        assert!(matches!(
            p.begin_sample(BusySample::Unavailable, ms(20), input),
            Err(SkipReason::LatencyBudget)
        ));
        p.reset();
        // Source rate may fall if unique successful delivery truly increases.
        input.delivery.processed = Some(rate(4, 80.0, Some(30)));
        assert!(p
            .begin_sample(BusySample::Unavailable, ms(20), input)
            .is_ok());
        assert!(!p.report().calibrating);
        assert_eq!(p.report().busy_percent, None);
    }

    #[test]
    fn unknown_busy_is_not_permission_to_probe_unboundedly() {
        let mut config = LiveBudgetConfig::maximize_delivered_without_counter(ms(34));
        config.retry_gap = 2;
        let mut p = LiveBudgetPolicy::new(config).unwrap();
        let mut input = measured();
        input.estimated = None;
        assert!(p
            .begin_sample(BusySample::Unavailable, ms(25), input)
            .is_ok());
        for _ in 0..2 {
            assert!(matches!(
                p.begin_sample(BusySample::Unavailable, ms(25), input),
                Err(SkipReason::BudgetUnavailable)
            ));
        }
        p.start_call();
        assert!(p
            .begin_sample(BusySample::Unavailable, ms(25), input)
            .is_ok());
        assert!(p.report().calibrating);
        p.reset();
        input.estimated = Some(CostEstimate {
            total: ms(2),
            gpu: ms(4),
            tail: ms(1),
        });
        assert!(matches!(
            p.begin_sample(BusySample::Unavailable, ms(25), input),
            Err(SkipReason::BudgetUnavailable)
        ));
    }

    #[test]
    fn useful_output_rejects_resized_cancelled_and_original_ready() {
        let t = Instant::now();
        let slot = UsefulOutput {
            epoch: 4,
            size: (1280, 720),
            slot_deadline: t + ms(20),
            next_original_deadline: t + ms(25),
            generated_copy_cost: Some(ms(3)),
            original_copy_cost: Some(ms(4)),
            safety_margin: ms(1),
        };
        let current = CurrentOutput {
            epoch: 4,
            size: (1280, 720),
            cancelled: false,
            original_ready: false,
        };
        assert_eq!(slot.latest_copy_start().unwrap(), t + ms(17));
        assert!(slot.permit(current, t + ms(16)).is_ok());
        assert_eq!(
            slot.permit(current, t + ms(17)),
            Err(OutputRejection::Deadline)
        );
        assert_eq!(
            slot.permit(
                CurrentOutput {
                    epoch: 5,
                    ..current
                },
                t
            ),
            Err(OutputRejection::StaleEpoch)
        );
        assert_eq!(
            slot.permit(
                CurrentOutput {
                    size: (720, 1280),
                    ..current
                },
                t
            ),
            Err(OutputRejection::Resized)
        );
        assert_eq!(
            slot.permit(
                CurrentOutput {
                    cancelled: true,
                    ..current
                },
                t
            ),
            Err(OutputRejection::Cancelled)
        );
        assert_eq!(
            slot.permit(
                CurrentOutput {
                    original_ready: true,
                    ..current
                },
                t
            ),
            Err(OutputRejection::OriginalReady)
        );
        assert_eq!(
            UsefulOutput {
                original_copy_cost: None,
                ..slot
            }
            .permit(current, t),
            Err(OutputRejection::UnknownCopyCost)
        );
    }
    #[test]
    fn measured_copy_reserve_preserves_all_original_deadlines_in_fake_stream() {
        let base = Instant::now();
        let mut original_count = 0;
        let mut generated_count = 0;
        let mut late_count = 0;
        let current = CurrentOutput {
            epoch: 1,
            size: (1920, 1080),
            cancelled: false,
            original_ready: false,
        };
        // 40 Hz base, measured 4ms original copy, 3ms generated copy.
        // Alternating render completion times simulate budget misses and GPU
        // work already in flight; no generated frame is queued for catch-up.
        for i in 0..100u64 {
            let start = base + ms(i * 25);
            let original_due = start + ms(25);
            let frame = UsefulOutput {
                epoch: 1,
                size: (1920, 1080),
                slot_deadline: start + ms(20),
                next_original_deadline: original_due,
                generated_copy_cost: Some(ms(3)),
                original_copy_cost: Some(ms(4)),
                safety_margin: ms(1),
            };
            let now = start + ms(if i % 2 == 0 { 10 } else { 23 });
            // A late worker completion doesn't block the owner. Its output
            // is dropped; original copying starts at the reserved latest time.
            let original_start = original_due - ms(4);
            if frame.permit(current, now).is_ok() {
                generated_count += 1;
                assert!(now + ms(3) < original_start);
            } else {
                late_count += 1;
            }
            assert_eq!(original_start + ms(4), original_due);
            original_count += 1;
        }
        assert_eq!((original_count, generated_count, late_count), (100, 50, 50));
    }
    #[test]
    fn unknown_latency_does_not_certify_gain_and_unknown_gpu_query_is_explicit() {
        let mut p = LiveBudgetPolicy::new(LiveBudgetConfig::maximize_delivered()).unwrap();
        let mut input = measured();
        input.delivery = DeliveryEvidence {
            baseline: Some(rate(1, 50.0, None)),
            processed: Some(rate(2, 80.0, None)),
        };
        p.start_call();
        assert!(p.begin(99, ms(20), input).is_ok());
        assert!(p.report().calibrating);
        p.dispatched();
        p.completed(None);
        assert!(p.report().dispatched && p.report().completed && p.report().gpu_time.is_none());
        input.delivery.processed = Some(rate(3, 0.0, None));
        p.start_call();
        assert!(matches!(
            p.begin(99, ms(20), input),
            Err(SkipReason::NoNetGain)
        ));
    }
}
