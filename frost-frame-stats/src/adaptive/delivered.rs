//! Opt-in measured-throughput policy. Unlike the conservative [`super::Policy`],
//! this policy can accept lower source FPS when the **observed** output rate is
//! still materially better than a comparable OFF baseline. It never uses GPU
//! utilization as a hard skip threshold and never measures/plans an engine job.
//!
//! The pipeline must continue copying originals, bound generated work to its own
//! real deadlines, discard late/foreign-epoch results, and provide actual recent
//! measurements. `Advice::Generate` is a requested setting, not a promised FPS.
//! Callers report the setting actually in use, including OFF; comparing planned
//! slots, source counts, copied frames and physical confirmations is forbidden.
//! A renderer that cannot provide comparable observations stays in passthrough.
pub mod supervisor;

use super::Advice;
use crate::cadence::Mode;
use std::time::Duration;

const SETTLE: Duration = Duration::from_secs(1);
const BASELINE_STABLE: Duration = Duration::from_secs(2);
const GOOD: Duration = Duration::from_secs(2);
const BAD: Duration = Duration::from_millis(750);
const COOLDOWN: Duration = Duration::from_secs(3);
const MAX_RETRY: Duration = Duration::from_secs(24);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    pub mode: Mode,
    pub flow_percent: u8,
}
impl Setting {
    fn advice(self) -> Advice {
        Advice::Generate {
            mode: self.mode,
            flow_percent: self.flow_percent,
        }
    }
}

/// The backend confirms its currently applied setting; `None` means OFF. A
/// requested change does not cause the policy to assume it took effect.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub at: Duration,
    pub applied: Option<Setting>,
    /// Distinct input images observed during the reporting window. On X11
    /// this can be a capture proxy, not internal game FPS. Compare only
    /// like-for-like capture paths, sampling limits and reporting windows.
    pub source_fps: Option<f64>,
    /// Successful actual output copies/submissions; never planned slots.
    pub copies_fps: Option<f64>,
    /// Complete actual compositor feedback rate, or None when partial/absent.
    pub confirmed_fps: Option<f64>,
    pub budget: Option<MeasuredBudget>,
    pub cut: bool,
}

/// Measured p95 durations and queue state. `generation_deadline_misses` is an
/// observed engine/pipeline outcome, not a second deadline estimator. The
/// original capture/copy path is distinct from optional synth work: GPU batches
/// may overlap and are deliberately NOT multiplied by output FPS here.
#[derive(Clone, Copy, Debug)]
pub struct MeasuredBudget {
    pub capture_p95: Duration,
    pub copy_p95: Duration,
    pub capture_to_copy_p95: Duration,
    pub queue_p95: Duration,
    pub pending_generated: usize,
    pub generation_attempts: u64,
    pub generation_deadline_misses: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// User-requested target, capped by the observed/configured display refresh.
    pub target_fps: u32,
    pub refresh_hz: f64,
    pub min_source_fps: f64,
    /// Allow reduced base FPS, but never below this fraction of the OFF source.
    pub min_source_ratio: f64,
    pub max_capture_to_copy: Duration,
    pub max_queue: Duration,
    pub max_pending_generated: usize,
    /// Supported discrete flow settings in an inclusive 25/50/75/100 range.
    /// Caller supplies only values known supported by the renderer.
    pub minimum_flow: u8,
    pub preferred_flow: u8,
    pub adaptive_supported: bool,
    /// Periodic OFF reference refresh avoids comparing against a stale scene.
    pub baseline_max_age: Duration,
}
impl Config {
    pub fn new(target_fps: u32, refresh_hz: f64) -> Self {
        Self {
            target_fps,
            refresh_hz,
            min_source_fps: 20.,
            min_source_ratio: 0.60,
            max_capture_to_copy: Duration::from_millis(100),
            max_queue: Duration::from_millis(25),
            max_pending_generated: 3,
            minimum_flow: 50,
            preferred_flow: 100,
            adaptive_supported: true,
            baseline_max_age: Duration::from_secs(60),
        }
    }
    fn valid(self) -> bool {
        (20..=360).contains(&self.target_fps)
            && (20.0..=360.).contains(&self.refresh_hz)
            && (10.0..=360.).contains(&self.min_source_fps)
            && (0.25..=1.).contains(&self.min_source_ratio)
            && !self.max_capture_to_copy.is_zero()
            && !self.max_queue.is_zero()
            && (1..=64).contains(&self.max_pending_generated)
            && [25, 50, 75, 100].contains(&self.minimum_flow)
            && [25, 50, 75, 100].contains(&self.preferred_flow)
            && self.minimum_flow <= self.preferred_flow
            && self.baseline_max_age >= Duration::from_secs(10)
    }
    fn target(self) -> f64 {
        (self.target_fps as f64).min(self.refresh_hz)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RateBasis {
    Copies,
    Confirmed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    MeasuringOff,
    AwaitingSetting,
    TargetAlreadyMet,
    Trial,
    Profitable,
    NoGain,
    SourceFloor,
    Pressure,
    InsufficientMeasurements,
    Recalibrate,
    Cooldown,
}
#[derive(Clone, Copy, Debug)]
pub struct Decision {
    pub advice: Advice,
    pub reason: Reason,
    /// Confirmed only when both sides have complete compositor feedback;
    /// otherwise actual copies on both sides. None = no comparable series.
    pub basis: Option<RateBasis>,
    pub baseline_fps: Option<f64>,
    pub observed_fps: Option<f64>,
}
impl Decision {
    fn empty(advice: Advice, reason: Reason) -> Self {
        Self {
            advice,
            reason,
            basis: None,
            baseline_fps: None,
            observed_fps: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Rates {
    source: f64,
    copies: Option<f64>,
    confirmed: Option<f64>,
}
impl Rates {
    fn get(self, basis: RateBasis) -> Option<f64> {
        match basis {
            RateBasis::Copies => self.copies,
            RateBasis::Confirmed => self.confirmed,
        }
    }
    fn compare(self, active: Self) -> Option<(RateBasis, f64, f64)> {
        if let (Some(b), Some(a)) = (self.confirmed, active.confirmed) {
            return Some((RateBasis::Confirmed, b, a));
        }
        Some((RateBasis::Copies, self.copies?, active.copies?))
    }
    fn smooth(self, next: Self) -> Self {
        let avg = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => Some(0.8 * a + 0.2 * b),
            (_, b) => b,
        };
        Self {
            source: 0.8 * self.source + 0.2 * next.source,
            copies: avg(self.copies, next.copies),
            confirmed: avg(self.confirmed, next.confirmed),
        }
    }
}
#[derive(Clone, Copy)]
struct Baseline {
    rates: Rates,
    stable_since: Duration,
    last: Duration,
}
#[derive(Clone, Copy)]
struct Best {
    setting: Setting,
    rates: Rates,
}

/// A slow supervisory policy, not a per-frame GPU admission controller. Sample
/// at ~100–500 ms, after the backend has published a comparable observation
/// window. It freezes the OFF reference during generation, periodically
/// remeasures it, and requires sustained gain before trying a new setting.
pub struct MaximizePolicy {
    config: Config,
    fixed: Option<Mode>,
    baseline: Option<Baseline>,
    best: Option<Best>,
    previous_best: Option<Best>,
    desired: Option<Setting>,
    applied: Option<Setting>,
    applied_since: Option<Duration>,
    requested_at: Duration,
    last: Option<Duration>,
    good_since: Option<Duration>,
    bad_since: Option<Duration>,
    resume: Duration,
    retry: Duration,
    last_decision: Decision,
}
impl MaximizePolicy {
    pub fn new(config: Config) -> Option<Self> {
        config.valid().then(|| Self {
            config,
            fixed: None,
            baseline: None,
            best: None,
            previous_best: None,
            desired: None,
            applied: None,
            applied_since: None,
            requested_at: Duration::ZERO,
            last: None,
            good_since: None,
            bad_since: None,
            resume: Duration::ZERO,
            retry: COOLDOWN,
            last_decision: Decision::empty(Advice::Passthrough, Reason::MeasuringOff),
        })
    }
    fn advice(&self) -> Advice {
        self.desired.map_or(Advice::Passthrough, Setting::advice)
    }
    fn request(&mut self, setting: Option<Setting>, at: Duration) {
        if self.desired != setting {
            self.desired = setting;
            self.requested_at = at;
            self.good_since = None;
            self.bad_since = None;
        }
    }
    fn reset_reference(&mut self, at: Duration) {
        self.request(None, at);
        self.baseline = None;
        self.best = None;
        self.previous_best = None;
        self.applied_since = Some(at);
        self.good_since = None;
        self.bad_since = None;
        self.resume = at.saturating_add(COOLDOWN);
    }
    fn rates(&self, s: Sample) -> Option<Rates> {
        // Copy rates may exceed refresh (not physical). We keep them visible,
        // but useful throughput is capped by the display during decisions.
        let rate = |x: Option<f64>| x.filter(|x| (0.0..=2000.).contains(x));
        let source = rate(s.source_fps)?.max(0.);
        let copies = rate(s.copies_fps);
        let confirmed = rate(s.confirmed_fps);
        if copies.is_none() && confirmed.is_none() {
            return None;
        }
        Some(Rates {
            source,
            copies,
            confirmed,
        })
    }
    fn budget(&self, s: Sample, source: f64) -> Option<(bool, bool)> {
        let b = s.budget?;
        if b.generation_deadline_misses > b.generation_attempts || source <= 0. {
            return None;
        }
        let c = self.config;
        let hard = b.capture_to_copy_p95 > c.max_capture_to_copy
            || b.queue_p95 > c.max_queue
            || b.pending_generated > c.max_pending_generated;
        // Capture is paid per input, copy per delivered submission. This is
        // a conservative upgrade gate, not measured GPU utilization.
        let phase_load = s
            .copies_fps
            .filter(|r| (0.0..=2000.).contains(r))
            .map(|copies| b.capture_p95.as_secs_f64() * source + b.copy_p95.as_secs_f64() * copies);
        let missed = if b.generation_attempts == 0 {
            0.
        } else {
            b.generation_deadline_misses as f64 / b.generation_attempts as f64
        };
        let upgrade_margin = !hard
            && phase_load.is_some_and(|load| load <= 0.80)
            && b.capture_to_copy_p95 <= c.max_capture_to_copy.mul_f64(0.80)
            && b.queue_p95 <= c.max_queue.mul_f64(0.50)
            && missed <= 0.15
            && b.pending_generated < c.max_pending_generated;
        Some((hard, upgrade_margin))
    }
    fn gain(&self, base: f64, actual: f64) -> bool {
        actual.min(self.config.refresh_hz)
            >= base.min(self.config.refresh_hz) + (base * 0.05).max(3.)
    }
    fn compare(&self, rates: Rates, reason: Reason) -> Decision {
        let mut d = Decision::empty(self.advice(), reason);
        if let Some((basis, b, a)) = self.baseline.and_then(|b| b.rates.compare(rates)) {
            d.basis = Some(basis);
            d.baseline_fps = Some(b);
            d.observed_fps = Some(a);
        }
        d
    }
    fn initial(&self) -> Setting {
        Setting {
            mode: self.fixed.unwrap_or(Mode::X2),
            flow_percent: self.config.minimum_flow,
        }
    }
    fn fail(&mut self, now: Duration, current: Setting) -> Option<Setting> {
        // Roll back to prior proven output if available; otherwise OFF. Every
        // failed trial increases the wait before another opportunistic upgrade.
        let measured = self
            .best
            .filter(|b| b.setting != current)
            .or(self.previous_best.filter(|b| b.setting != current));
        let fallback = measured.map(|b| b.setting);
        // Forget the failed setting. Otherwise rolling down a proven quality
        // improvement could immediately roll back UP to the just failed mode.
        self.best = measured;
        self.previous_best = None;
        if fallback.is_none() {
            self.baseline = None;
        }
        self.retry = (self.retry * 2).min(MAX_RETRY);
        self.resume = now.saturating_add(self.retry);
        self.request(fallback, now);
        fallback
    }
    fn next_setting(&self, current: Setting, rates: Rates, observed: f64) -> Option<Setting> {
        let target = self.config.target();
        if observed.min(self.config.refresh_hz) >= target * 0.95 {
            // Throughput already meets the goal: opportunistically recover
            // quality only after the stable measured margin check.
            if current.flow_percent < self.config.preferred_flow {
                return Some(Setting {
                    flow_percent: (current.flow_percent + 25).min(self.config.preferred_flow),
                    ..current
                });
            }
            return None;
        }
        if self.fixed.is_some() {
            return None;
        }
        if self.config.adaptive_supported
            && current.mode == Mode::X2
            && rates.source * 2. < target * 0.95
        {
            return Some(Setting {
                mode: Mode::Adaptive {
                    target_fps: target.floor() as u32,
                },
                ..current
            });
        }
        // Higher factors are useful only if current theoretical throughput is
        // below target; if actual delivery falls short despite enough planned
        // throughput, more synthetic work is not a justified upgrade.
        let mode = match current.mode {
            Mode::X2 if rates.source * 2. < target * 0.95 => Mode::X3,
            Mode::X3 if rates.source * 3. < target * 0.95 => Mode::X4,
            _ => return None,
        };
        Some(Setting { mode, ..current })
    }
    pub fn update(&mut self, s: Sample) -> Decision {
        self.update_inner(s, false, Duration::from_secs(1))
    }
    fn update_inner(&mut self, s: Sample, pacing_pressure: bool, max_step: Duration) -> Decision {
        if !s.cut && self.last >= Some(s.at) {
            return self.last_decision;
        }
        let gap = self.last.is_some_and(|t| s.at.saturating_sub(t) > max_step);
        self.last = Some(s.at);
        let d = if gap || s.cut {
            self.reset_reference(s.at);
            Decision::empty(self.advice(), Reason::Recalibrate)
        } else {
            self.evaluate(s, pacing_pressure)
        };
        self.last_decision = d;
        d
    }
    fn evaluate(&mut self, s: Sample, pacing_pressure: bool) -> Decision {
        if self.applied != s.applied || self.applied_since.is_none() {
            self.applied = s.applied;
            self.applied_since = Some(s.at);
            self.good_since = None;
            self.bad_since = None;
        }
        if s.applied != self.desired {
            // A rejected/ignored trial cannot leave the policy permanently
            // expecting measurements from a setting that was never applied.
            if s.at.saturating_sub(self.requested_at) > Duration::from_secs(2)
                && self.desired.is_some()
            {
                self.reset_reference(s.at);
            }
            return Decision::empty(self.advice(), Reason::AwaitingSetting);
        }
        let Some(rates) = self.rates(s) else {
            self.reset_reference(s.at);
            return Decision::empty(self.advice(), Reason::InsufficientMeasurements);
        };
        let Some((pressure, margin)) = self.budget(s, rates.source) else {
            self.reset_reference(s.at);
            return Decision::empty(self.advice(), Reason::InsufficientMeasurements);
        };
        let pressure = pressure || pacing_pressure;
        if s.applied.is_none() {
            if s.at.saturating_sub(self.applied_since.unwrap_or(s.at)) < SETTLE {
                return self.compare(rates, Reason::MeasuringOff);
            }
            // OFF comparison must represent a comparable ungenerated output;
            // if copies still include stale generated work, wait for a clean window.
            let output = rates.confirmed.or(rates.copies).unwrap_or(0.);
            if rates.source < self.config.min_source_fps
                // An OFF copy path dropping many inputs depresses the
                // reference, creating apparent gains without added throughput.
                // Check copies even if complete feedback is also available.
                // A lower confirmed rate alone can reflect genuine discards.
                || rates.copies.is_some_and(|fps|
                    (fps-rates.source).abs() > rates.source*0.20 + 1.)
                || output > rates.source * 1.20 + 1.
                || output <= 0.
                || pressure
            {
                self.baseline = None;
                return self.compare(rates, Reason::MeasuringOff);
            }
            match self.baseline.as_mut() {
                Some(b)
                    if b.rates
                        .compare(rates)
                        .is_some_and(|(_, old, new)| (new - old).abs() <= old * 0.15 + 1.)
                        && (b.rates.source - rates.source).abs() <= b.rates.source * 0.15 + 1. =>
                {
                    b.rates = b.rates.smooth(rates);
                    b.last = s.at;
                }
                _ => {
                    self.baseline = Some(Baseline {
                        rates,
                        stable_since: s.at,
                        last: s.at,
                    })
                }
            }
            let b = self.baseline.unwrap();
            if s.at.saturating_sub(b.stable_since) < BASELINE_STABLE || s.at < self.resume {
                return self.compare(
                    rates,
                    if s.at < self.resume {
                        Reason::Cooldown
                    } else {
                        Reason::MeasuringOff
                    },
                );
            }
            let base = b.rates.confirmed.or(b.rates.copies).unwrap_or(0.);
            if self.config.target() <= base + (base * 0.05).max(3.) {
                return self.compare(rates, Reason::TargetAlreadyMet);
            }
            if !margin {
                return self.compare(rates, Reason::Pressure);
            }
            self.best = None;
            self.previous_best = None;
            self.resume = s.at.saturating_add(COOLDOWN);
            self.request(Some(self.initial()), s.at);
            return self.compare(rates, Reason::Trial);
        }
        let current = s.applied.unwrap();
        let Some(b) = self.baseline else {
            self.reset_reference(s.at);
            return self.compare(rates, Reason::MeasuringOff);
        };
        // Reference only OFF measurements; never reduce the baseline to a
        // generation-impaired source rate. Large sustained positive drift or
        // a periodic refresh remeasures the baseline (and a cut resets it).
        if s.at.saturating_sub(b.last) > self.config.baseline_max_age {
            self.reset_reference(s.at);
            return self.compare(rates, Reason::Recalibrate);
        }
        let Some((basis, base, observed)) = b.rates.compare(rates) else {
            self.reset_reference(s.at);
            return self.compare(rates, Reason::InsufficientMeasurements);
        };
        let floor = self
            .config
            .min_source_fps
            .max(b.rates.source * self.config.min_source_ratio);
        if rates.source < floor {
            let mut decision = self.compare(rates, Reason::SourceFloor);
            self.fail(s.at, current);
            decision.advice = self.advice();
            return decision;
        }
        if s.at.saturating_sub(self.applied_since.unwrap_or(s.at)) < SETTLE {
            return self.compare(rates, Reason::Trial);
        }
        let gain = self.gain(base, observed);
        let weaker = self
            .best
            .filter(|best| best.setting != current)
            .and_then(|best| best.rates.get(basis))
            .is_some_and(|best| {
                observed.min(self.config.refresh_hz) + (best * 0.03).max(2.)
                    < best.min(self.config.refresh_hz)
            });
        if pressure || !gain || weaker {
            self.good_since = None;
            let since = *self.bad_since.get_or_insert(s.at);
            let mut decision = self.compare(
                rates,
                if pressure {
                    Reason::Pressure
                } else {
                    Reason::NoGain
                },
            );
            if s.at.saturating_sub(since) >= BAD {
                self.fail(s.at, current);
                decision.advice = self.advice();
            }
            return decision;
        }
        self.bad_since = None;
        let good = *self.good_since.get_or_insert(s.at);
        if s.at.saturating_sub(good) < GOOD {
            return self.compare(rates, Reason::Trial);
        }
        if rates.source > b.rates.source * 1.25 + 3. {
            self.reset_reference(s.at);
            return self.compare(rates, Reason::Recalibrate);
        }
        let better = self
            .best
            .and_then(|best| best.rates.get(basis))
            .is_none_or(|old| {
                observed.min(self.config.refresh_hz) > (old.min(self.config.refresh_hz) + 1.)
                    || (observed.min(self.config.refresh_hz) + 1.
                        >= old.min(self.config.refresh_hz)
                        && self
                            .best
                            .is_some_and(|best| current.flow_percent > best.setting.flow_percent))
            });
        if better {
            if self.best.is_some_and(|b| b.setting != current) {
                self.previous_best = self.best;
            }
            self.best = Some(Best {
                setting: current,
                rates,
            });
        }
        if margin && s.at >= self.resume {
            if let Some(next) = self.next_setting(current, rates, observed) {
                self.resume = s.at.saturating_add(COOLDOWN);
                self.request(Some(next), s.at);
                return self.compare(rates, Reason::Trial);
            }
        }
        self.compare(rates, Reason::Profitable)
    }
}

#[cfg(test)]
mod tests;
