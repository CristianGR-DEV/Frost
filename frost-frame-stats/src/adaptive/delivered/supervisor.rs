//! Optional pipeline entry point for independent one-second reports.
//! Supply events from [sample.at - 1s, sample.at), never reuse a closed
//! rolling snapshot at a shared boundary. Keep one supervisor per output.
//! Start a new instance on clock/target changes. Report cuts immediately.
//! Applied settings must cover the whole report. Do not mix capture paths.
//! Source may be a capture proxy. Copies are successful submissions only.
//! Confirmed means complete compositor feedback, not physical scan-out.

use super::*;

/// P95 and P99 of successive successful copy times from the same window.
/// GPU pressure is inferred only from actual missed deadlines, not GPU %.
#[derive(Clone, Copy, Debug)]
pub struct CopyGaps {
    pub p95: Duration,
    pub p99: Duration,
}

pub struct Supervisor {
    policy: MaximizePolicy,
    end: Option<Duration>,
}

impl Supervisor {
    /// None enables adaptive factors. Fixed modes may fall back to OFF
    /// or adjust flow quality, but never switch to another multiplier.
    pub fn new(config: Config, fixed: Option<Mode>) -> Option<Self> {
        if matches!(fixed, Some(Mode::Adaptive { .. })) {
            return None;
        }
        let mut policy = MaximizePolicy::new(config)?;
        policy.fixed = fixed;
        Some(Self { policy, end: None })
    }

    /// None means no independent observation. Do not count it as another
    /// vote. A missing full report recalibrates via the policy's gap guard.
    pub fn observe(&mut self, mut sample: Sample, gaps: Option<CopyGaps>) -> Option<Decision> {
        if !sample.cut {
            let start = sample.at.checked_sub(Duration::from_secs(1))?;
            if self.end.is_some_and(|end| start < end) {
                return None;
            }
        }
        self.end = Some(sample.at);
        let valid = gaps.filter(|g| !g.p95.is_zero() && g.p99 >= g.p95);
        let mut pressure = false;
        match (sample.copies_fps, valid) {
            (Some(rate), Some(g)) if rate.is_finite() && rate > 0. && rate <= 2000. => {
                // A high mean can hide bursts. Require sustained bad tails
                // through the existing BAD timer before rolling back.
                pressure = g.p95.as_secs_f64() * rate > 2.0 || g.p99.as_secs_f64() * rate > 4.0;
            }
            _ => sample.budget = None,
        }
        if let Some(b) = sample.budget {
            pressure |= sample.applied.is_some()
                && b.generation_attempts >= 8
                && b.generation_deadline_misses > b.generation_attempts / 2;
        }
        Some(
            self.policy
                .update_inner(sample, pressure, Duration::from_millis(1500)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(t: u64) -> Duration {
        Duration::from_millis(t)
    }
    fn gaps() -> Option<CopyGaps> {
        Some(CopyGaps {
            p95: ms(21),
            p99: ms(24),
        })
    }
    fn sample(t: u64, applied: Option<Setting>) -> Sample {
        Sample {
            at: ms(t),
            applied,
            source_fps: Some(if applied.is_some() { 40. } else { 50. }),
            copies_fps: Some(if applied.is_some() { 80. } else { 50. }),
            confirmed_fps: None,
            cut: false,
            budget: Some(MeasuredBudget {
                capture_p95: ms(3),
                copy_p95: ms(2),
                capture_to_copy_p95: ms(30),
                queue_p95: ms(1),
                pending_generated: 0,
                generation_attempts: 40,
                generation_deadline_misses: 0,
            }),
        }
    }
    #[test]
    fn jitter_and_invalid_off_never_create_a_trial() {
        let mut p = Supervisor::new(Config::new(120, 144.), None).unwrap();
        for t in [1000, 2500, 3500, 4500, 5500] {
            let mut s = sample(t, None);
            s.copies_fps = Some(18.);
            let d = p.observe(s, gaps()).unwrap();
            assert_eq!(d.reason, Reason::MeasuringOff);
            assert_eq!(d.advice, Advice::Passthrough);
        }
        let d = p.observe(sample(7001, None), gaps()).unwrap();
        assert_eq!(d.reason, Reason::Recalibrate);
        assert!(p.observe(sample(7001, None), gaps()).is_none());
    }

    fn trial() -> (Supervisor, Setting) {
        let mut p = Supervisor::new(Config::new(120, 144.), Some(Mode::X2)).unwrap();
        for i in 1..=4 {
            let d = p.observe(sample(i * 1000, None), gaps()).unwrap();
            assert!(p.observe(sample(i * 1000 + 500, None), gaps()).is_none());
            if let Advice::Generate { mode, flow_percent } = d.advice {
                assert_eq!(i, 4);
                assert_eq!(mode, Mode::X2);
                return (p, Setting { mode, flow_percent });
            }
        }
        panic!("no clean OFF reference");
    }

    #[test]
    fn fifty_to_forty_eighty_copies_stays_fixed() {
        let (mut p, x) = trial();
        for i in 5..=15 {
            let d = p.observe(sample(i * 1000, Some(x)), gaps()).unwrap();
            assert_eq!(d.advice, x.advice());
            if i >= 8 {
                assert_eq!(d.reason, Reason::Profitable);
                assert_eq!(d.basis, Some(RateBasis::Copies));
                assert_eq!((d.baseline_fps, d.observed_fps), (Some(50.), Some(80.)));
            }
        }
    }

    #[test]
    fn sustained_no_gain_bad_tails_and_deadlines_roll_back() {
        for case in 0..3 {
            let (mut p, x) = trial();
            for i in 5..=7 {
                let mut s = sample(i * 1000, Some(x));
                let mut g = gaps();
                match case {
                    0 => {
                        s.copies_fps = Some(51.);
                        s.confirmed_fps = Some(50.);
                    }
                    1 => g.as_mut().unwrap().p99 = ms(60),
                    _ => s.budget.as_mut().unwrap().generation_deadline_misses = 30,
                }
                let d = p.observe(s, g).unwrap();
                if i < 7 {
                    assert_eq!(d.advice, x.advice());
                } else {
                    assert_eq!(d.advice, Advice::Passthrough);
                    assert_eq!(
                        d.reason,
                        if case == 0 {
                            Reason::NoGain
                        } else {
                            Reason::Pressure
                        }
                    );
                    assert_eq!(d.basis, Some(RateBasis::Copies));
                }
            }
        }
    }

    #[test]
    fn absent_or_zero_capture_and_expensive_copy() {
        for fps in [None, Some(0.)] {
            let (mut p, x) = trial();
            let mut s = sample(5000, Some(x));
            s.source_fps = fps;
            let d = p.observe(s, gaps()).unwrap();
            assert_eq!(d.reason, Reason::InsufficientMeasurements);
            assert_eq!(d.advice, Advice::Passthrough);
        }
        let (p, x) = trial();
        let mut s = sample(5000, Some(x));
        s.budget.as_mut().unwrap().copy_p95 = ms(10);
        assert_eq!(p.policy.budget(s, 40.), Some((false, false)));
    }
}
