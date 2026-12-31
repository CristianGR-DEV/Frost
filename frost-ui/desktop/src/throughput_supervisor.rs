//! Future explicit Adaptive+Maximize supervisor glue. The per-frame GPU
//! budget remains independent; never silently change user-selected fixed X2/3/4.
//! This module is not wired into the current diagnostic candidate. Caller must
//! apply requested settings at a clean source epoch, then acknowledge applied
//! state. All rates are same-metric X11 copies; physical confirmation is absent.
use frost_frame_stats::{
    adaptive::{
        delivered::{Config, Decision, MaximizePolicy, MeasuredBudget, Sample, Setting},
        Advice,
    },
    rolling::Snapshot,
};
use std::{collections::VecDeque, time::Duration};

const WINDOW: Duration = Duration::from_secs(1);
const CAPACITY: usize = 512;
struct Durations {
    data: VecDeque<(Duration, Duration)>,
    scratch: Vec<Duration>,
}
impl Default for Durations {
    fn default() -> Self {
        Self {
            data: VecDeque::with_capacity(CAPACITY),
            scratch: Vec::with_capacity(CAPACITY),
        }
    }
}
impl Durations {
    fn add(&mut self, at: Duration, value: Duration) {
        if self.data.len() == CAPACITY {
            self.data.pop_front();
        }
        self.data.push_back((at, value));
    }
    fn p95(&mut self, now: Duration) -> Option<Duration> {
        while self
            .data
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > WINDOW)
        {
            self.data.pop_front();
        }
        self.scratch.clear();
        self.scratch.extend(self.data.iter().map(|(_, d)| *d));
        if self.scratch.is_empty() {
            return None;
        }
        self.scratch.sort_unstable();
        Some(self.scratch[(self.scratch.len() * 95).div_ceil(100) - 1])
    }
}
#[derive(Default)]
pub(crate) struct Measurements {
    capture: Durations,
    copy: Durations,
    late_queue: Durations,
    attempts: VecDeque<(Duration, bool)>,
}
impl Measurements {
    pub(crate) fn capture(&mut self, at: Duration, cost: Duration) {
        self.capture.add(at, cost);
    }
    pub(crate) fn copy(&mut self, at: Duration, cost: Duration, late_from_due: Duration) {
        self.copy.add(at, cost);
        self.late_queue.add(at, late_from_due);
    }
    pub(crate) fn attempt(&mut self, at: Duration, missed: bool) {
        if self.attempts.len() == CAPACITY {
            self.attempts.pop_front();
        }
        self.attempts.push_back((at, missed));
    }
    fn budget(
        &mut self,
        now: Duration,
        snapshot: Snapshot,
        pending: usize,
    ) -> Option<MeasuredBudget> {
        while self
            .attempts
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > WINDOW)
        {
            self.attempts.pop_front();
        }
        Some(MeasuredBudget {
            capture_p95: self.capture.p95(now)?,
            copy_p95: self.copy.p95(now)?,
            capture_to_copy_p95: snapshot.capture_to_submit.samples.p95?,
            queue_p95: self.late_queue.p95(now)?,
            pending_generated: pending,
            generation_attempts: self.attempts.len() as u64,
            generation_deadline_misses: self.attempts.iter().filter(|(_, m)| *m).count() as u64,
        })
    }
}
pub(crate) struct Supervisor {
    policy: MaximizePolicy,
    applied: Option<Setting>,
    measurements: Measurements,
    last: Option<Decision>,
}
impl Supervisor {
    pub(crate) fn new(target: u32, refresh: u32) -> Option<Self> {
        let mut config = Config::new(target, refresh as f64);
        // Flow scale remains full until the optional reduced-flow kernel is
        // validated inside the attached-window pipeline.
        config.minimum_flow = 100;
        config.preferred_flow = 100;
        Some(Self {
            policy: MaximizePolicy::new(config)?,
            applied: None,
            measurements: Measurements::default(),
            last: None,
        })
    }
    pub(crate) fn applied(&self) -> Option<Setting> {
        self.applied
    }
    pub(crate) fn observations(&mut self) -> &mut Measurements {
        &mut self.measurements
    }
    /// Acknowledge *only* after caller discards pending old epoch output and
    /// actually installs the requested mode. Reset stage history, not policy.
    pub(crate) fn switched(&mut self, applied: Option<Setting>) {
        if self.applied != applied {
            self.applied = applied;
            self.measurements = Measurements::default();
        }
    }
    pub(crate) fn decision(&self) -> Option<Decision> {
        self.last
    }
    /// No sample means no evidence; never infer a baseline from no overlay
    /// copies while the real game is visible independently of Frost.
    pub(crate) fn sample(
        &mut self,
        now: Duration,
        snapshot: Snapshot,
        pending: usize,
        cut: bool,
    ) -> Option<Decision> {
        if !cut
            && (snapshot.span < Duration::from_millis(750)
                || !snapshot.source.complete
                || !snapshot.submitted.complete)
        {
            return self.last;
        }
        let budget = self.measurements.budget(now, snapshot, pending);
        if !cut && budget.is_none() {
            return self.last;
        }
        let d = self.policy.update(Sample {
            at: now,
            applied: self.applied,
            source_fps: snapshot.source.per_second,
            copies_fps: snapshot.submitted.per_second,
            confirmed_fps: None,
            budget,
            cut,
        });
        self.last = Some(d);
        Some(d)
    }
    pub(crate) fn requested(d: Decision) -> Option<Setting> {
        match d.advice {
            Advice::Generate { mode, flow_percent } => Some(Setting { mode, flow_percent }),
            Advice::Passthrough | Advice::Skip => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frost_frame_stats::rolling::{Latency, Percentiles, Rate};
    fn sample(fps: f64) -> Snapshot {
        let rate = Rate {
            count: fps as usize,
            per_second: Some(fps),
            complete: true,
        };
        Snapshot {
            span: WINDOW,
            source: rate,
            submitted: rate,
            capture_to_submit: Latency {
                missing: 0,
                samples: Percentiles {
                    samples: fps as usize,
                    p50: Some(Duration::from_millis(4)),
                    p95: Some(Duration::from_millis(5)),
                    p99: Some(Duration::from_millis(6)),
                },
            },
            ..Default::default()
        }
    }
    #[test]
    fn requires_applied_off_and_measured_baseline_before_trial() {
        let mut supervisor = Supervisor::new(100, 144).unwrap();
        assert!(supervisor
            .sample(Duration::from_secs(1), Snapshot::default(), 0, false)
            .is_none());
        let mut trial = None;
        for i in 1..=12 {
            let now = Duration::from_millis(i * 500);
            let m = supervisor.observations();
            m.capture(now, Duration::from_millis(2));
            m.copy(now, Duration::from_millis(1), Duration::ZERO);
            let d = supervisor.sample(now, sample(50.), 0, false).unwrap();
            if let Some(request) = Supervisor::requested(d) {
                trial = Some(request);
                break;
            }
        }
        let trial = trial.expect("stable actual OFF baseline should permit a bounded trial");
        assert_eq!(trial.mode, frost_frame_stats::cadence::Mode::X2);
        assert_eq!(trial.flow_percent, 100);
        assert_eq!(supervisor.applied(), None); // request is not claimed to be active
        supervisor.switched(Some(trial));
        assert_eq!(supervisor.applied(), Some(trial));
    }
}
