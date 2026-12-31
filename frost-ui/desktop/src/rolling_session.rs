//! Bounded rolling pipeline measurements. The owner provides one monotonic
//! time origin. Only successful X11 copies count as submissions; this module
//! never invents presentation/scan-out feedback. Generation IDs are unique
//! within a session and tracked from completion until a possible copy.
use frost_frame_stats::{
    rolling::{Config, DropStage, RollingMetrics, Snapshot},
    Kind, SubmissionId,
};
use std::time::Duration;

pub(crate) struct Tracker {
    metrics: RollingMetrics,
    next_id: u64,
    epoch: u64,
    last_sample: Duration,
    cached: Option<Snapshot>,
}

impl Default for Tracker {
    fn default() -> Self {
        let window = Duration::from_secs(1);
        Self {
            // Max supported output 360Hz: 512/events in each bounded stream
            // makes ordinary 1s rates complete without per-frame allocations.
            metrics: RollingMetrics::new(
                Config {
                    window,
                    capacity: 512,
                },
                1,
                Duration::ZERO,
            )
            .expect("fixed valid rolling config"),
            next_id: 0,
            epoch: 1,
            last_sample: Duration::ZERO,
            cached: None,
        }
    }
}

impl Tracker {
    fn id(&mut self) -> Option<SubmissionId> {
        self.next_id = self.next_id.checked_add(1)?;
        Some(SubmissionId {
            generation: self.epoch,
            id: self.next_id,
        })
    }

    /// Reset on capture surface recreation, not on every source frame.
    /// A caller must discard old pending generated results at the same time.
    pub(crate) fn reset(&mut self, now: Duration) -> bool {
        let Some(epoch) = self.epoch.checked_add(1) else {
            return false;
        };
        if !self.metrics.reset(epoch, now) {
            return false;
        }
        self.epoch = epoch;
        self.next_id = 0;
        self.cached = None;
        self.last_sample = now;
        true
    }

    pub(crate) fn capture(&mut self, at: Duration) -> bool {
        self.metrics.source(self.epoch, at)
    }

    pub(crate) fn generated(&mut self, at: Duration) -> Option<SubmissionId> {
        let id = self.id()?;
        self.metrics.generated(id, at).then_some(id)
    }

    pub(crate) fn copy_original(&mut self, at: Duration, capture: Duration) -> bool {
        let Some(id) = self.id() else {
            return false;
        };
        self.metrics.submit(id, at, Kind::Real, Some(capture))
    }

    pub(crate) fn copy_generated(
        &mut self,
        id: SubmissionId,
        at: Duration,
        newer: Duration,
    ) -> bool {
        // Never allow an older epoch's output to appear in current measurements.
        self.metrics.submit(id, at, Kind::Generated, Some(newer))
    }

    pub(crate) fn dropped(&mut self, at: Duration, stage: DropStage, n: u64) -> bool {
        self.metrics.dropped(self.epoch, at, stage, n)
    }

    pub(crate) fn backlog(&mut self, at: Duration, count: usize) -> bool {
        self.metrics.backlog(self.epoch, at, count)
    }

    /// Caller supplies actual timestamp-query duration, not elapsed CPU time.
    /// `0 ms` from a skipped batch should not be supplied as a measurement.
    pub(crate) fn gpu_ms(&mut self, at: Duration, measured: f64) -> bool {
        if !measured.is_finite() || !(0. ..=10_000.).contains(&measured) {
            return false;
        }
        self.metrics
            .gpu_time(self.epoch, at, Duration::from_secs_f64(measured / 1000.))
    }

    /// Rebuild percentiles/rates at most ~2 times per second. Cached values
    /// are Copy and can be published alongside existing cumulative stats.
    pub(crate) fn due(&self, now: Duration) -> bool {
        now.saturating_sub(self.last_sample) >= Duration::from_millis(500)
    }
    pub(crate) fn sampled_at(&self, now: Duration) -> bool {
        self.cached.is_some() && self.last_sample == now
    }

    /// Only a new snapshot at exactly this instant may feed calibration.
    /// Keep the mutable rolling rings private and avoid a second percentile sort.
    pub(crate) fn sample_off(
        &mut self,
        now: Duration,
        calibration: &mut frost_frame_stats::rolling::reference::Calibration,
    ) -> (Option<Snapshot>, frost_frame_stats::rolling::reference::Evidence) {
        use frost_frame_stats::rolling::reference::Evidence;
        if !self.due(now) {
            return (self.cached, Evidence::Ignored);
        }
        let Some(snapshot) = self.metrics.snapshot(now) else {
            // A missing observation cannot bridge two valid windows.
            *calibration = Default::default();
            return (self.cached, Evidence::Unavailable);
        };
        let evidence = calibration.observe(&self.metrics, now, true);
        self.cached = Some(snapshot);
        self.last_sample = now;
        (self.cached, evidence)
    }

    pub(crate) fn sample(&mut self, now: Duration, force: bool) -> Option<Snapshot> {
        if force || now.saturating_sub(self.last_sample) >= Duration::from_millis(500) {
            if let Some(snapshot) = self.metrics.snapshot(now) {
                self.cached = Some(snapshot);
                self.last_sample = now;
            }
        }
        self.cached
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn reference_requires_fresh_complete_off_windows_in_one_epoch() {
        use frost_frame_stats::rolling::reference::{Calibration, Evidence};
        let mut t = Tracker::default();
        let mut calibration = Calibration::default();
        let feed = |t: &mut Tracker, start: u64| {
            for i in 0..50 {
                let at = ms(start + 20 * i);
                assert!(t.capture(at));
                assert!(t.copy_original(at, at));
            }
        };
        feed(&mut t, 0);
        assert_eq!(t.sample_off(ms(1000), &mut calibration).1, Evidence::Candidate);
        assert_eq!(t.sample_off(ms(1000), &mut calibration).1, Evidence::Ignored);
        feed(&mut t, 1000);
        assert!(t.dropped(ms(1990), DropStage::Renderer, 1));
        assert_eq!(t.sample_off(ms(2000), &mut calibration).1, Evidence::Unavailable);
        feed(&mut t, 2000);
        assert_eq!(t.sample_off(ms(3000), &mut calibration).1, Evidence::Candidate);
        assert!(t.reset(ms(3000)));
        feed(&mut t, 3000);
        assert_eq!(t.sample_off(ms(4000), &mut calibration).1, Evidence::Candidate);
        feed(&mut t, 4000);
        assert!(t.generated(ms(4990)).is_some());
        assert_eq!(t.sample_off(ms(5000), &mut calibration).1, Evidence::Unavailable);
    }

    #[test]
    fn records_completion_and_copy_separately_and_no_physical_feedback() {
        let mut t = Tracker::default();
        assert!(t.capture(ms(10)) && t.capture(ms(44)));
        let copied = t.generated(ms(52)).unwrap();
        let _dropped = t.generated(ms(52)).unwrap();
        assert!(t.gpu_ms(ms(52), 7.5));
        assert!(t.copy_original(ms(60), ms(10)));
        assert!(t.copy_generated(copied, ms(64), ms(44)));
        assert!(t.copy_original(ms(84), ms(44)));
        assert!(t.dropped(ms(65), DropStage::Renderer, 1));
        assert!(t.backlog(ms(65), 2));
        let s = t.sample(ms(500), false).unwrap();
        assert_eq!((s.source.count, s.generated.count), (2, 2));
        assert_eq!(
            (
                s.real_submitted.count,
                s.generated_submitted.count,
                s.submitted.count
            ),
            (2, 1, 3)
        );
        assert_eq!(s.capture_to_submit.samples.p95, Some(ms(50)));
        assert_eq!(s.capture_to_confirmed.samples.samples, 0);
        assert!(s.confirmed.per_second.is_none());
        assert_eq!(s.feedback.pending, 3);
        assert_eq!(s.drops.renderer, 1);
        assert_eq!(s.backlog, Some(2));
        assert_eq!(s.gpu_time.p50, Some(Duration::from_micros(7500)));
        assert!(!t.gpu_ms(ms(90), f64::NAN));
    }

    #[test]
    fn epoch_reset_rejects_late_generations_and_samples() {
        let mut t = Tracker::default();
        assert!(t.capture(ms(10)));
        let id = t.generated(ms(20)).unwrap();
        assert!(t.reset(ms(25)));
        assert!(!t.copy_generated(id, ms(30), ms(10)));
        assert!(t.capture(ms(30)));
        assert!(t.copy_original(ms(36), ms(30)));
        let s = t.sample(ms(650), false).unwrap();
        assert_eq!(s.generated.count, 0);
        assert_eq!(s.submitted.count, 1);
        assert_eq!(s.capture_to_submit.samples.p50, Some(ms(6)));
        let later = t.sample(ms(1700), false).unwrap();
        assert_eq!(later.submitted.count, 0);
        assert!(later.capture_to_submit.samples.p95.is_none());
    }
}
