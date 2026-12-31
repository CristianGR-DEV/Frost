//! OFF calibration for pipeline 09. Keep one Calibration per output. After
//! draining events, call RollingMetrics::snapshot(at) and, on success, call
//! observe immediately with the same monotonic timestamp. Pass true only
//! for a verified original-only path throughout the window. Reset metrics
//! to a higher epoch on cuts, target/size/rate changes and OFF/trial switches.
//! On Ready, freeze copies_per_second as SuccessfulCopies and start a fresh
//! trial epoch. Compare against successful copies on the same path only.
//!
//! Capture is a sampling proxy, not the game's internal source FPS. Copies
//! accepted by X11 do not measure physical presentation. This API deliberately
//! produces no display rate. It does not change policy, HUD or pipeline state.

use super::RollingMetrics;
use crate::Kind;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reference {
    pub epoch: u64,
    pub first_end: Duration,
    pub second_end: Duration,
    /// Duration per observation. Excludes any gap between observations.
    pub window: Duration,
    pub captures_per_second: f64,
    pub copies_per_second: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Evidence {
    /// Wrong snapshot time, stale epoch or non-increasing timestamp.
    Ignored,
    /// Missing, contaminated or incomplete evidence breaks the pair.
    Unavailable,
    /// A clean full window is waiting for an independent stable partner.
    Candidate,
    /// Does not replace the first candidate or advance its stability count.
    Overlap,
    Ready(Reference),
}

#[derive(Clone, Copy)]
struct Point {
    end: Duration,
    span: Duration,
    captures: f64,
    copies: f64,
}

#[derive(Default)]
pub struct Calibration {
    last: Option<(u64, Duration)>,
    first: Option<Point>,
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= a.min(b) * 0.15 + 1.
}

impl Calibration {
    /// Two equal complete windows of at least one second. Unlike the closed
    /// HUD snapshot, use [start,end) so a boundary event belongs only to the
    /// next observation. Allow up to 500 ms of reporting jitter between them.
    /// No allocations, no second snapshot or percentile sort.
    pub fn observe(&mut self, m: &RollingMetrics, at: Duration, off: bool) -> Evidence {
        if at != m.snapshot_at
            || self
                .last
                .is_some_and(|(epoch, t)| m.epoch < epoch || (m.epoch == epoch && at <= t))
        {
            return Evidence::Ignored;
        }
        if self.last.is_some_and(|(epoch, _)| epoch != m.epoch) {
            self.first = None;
        }
        self.last = Some((m.epoch, at));
        let span = at - m.floor;
        if !off
            || span != m.config.window
            || span < Duration::from_secs(1)
            || !m.source.complete()
            || !m.submitted.complete()
            || !m.generated.complete()
            || !m.drops.complete()
            || m.drops.events.iter().any(|(t, _)| *t < at)
            || m.generated.events.iter().any(|(t, _)| *t < at)
        {
            self.first = None;
            return Evidence::Unavailable;
        }
        let captures = m.source.events.iter().take_while(|(t, _)| *t < at).count();
        let mut copies = 0usize;
        for (_, entry) in m.submitted.events.iter().take_while(|(t, _)| *t < at) {
            if entry.kind != Kind::Real {
                self.first = None;
                return Evidence::Unavailable;
            }
            copies += 1;
        }
        let point = Point {
            end: at,
            span,
            captures: captures as f64 / span.as_secs_f64(),
            copies: copies as f64 / span.as_secs_f64(),
        };
        if point.captures.min(point.copies) < 15. || !close(point.captures, point.copies) {
            self.first = None;
            return Evidence::Unavailable;
        }
        if let Some(first) = self.first {
            if m.floor < first.end {
                return Evidence::Overlap;
            }
            if span == first.span
                && m.floor - first.end <= Duration::from_millis(500)
                && close(first.captures, point.captures)
                && close(first.copies, point.copies)
            {
                self.first = None;
                return Evidence::Ready(Reference {
                    epoch: m.epoch,
                    first_end: first.end,
                    second_end: at,
                    window: span,
                    captures_per_second: (first.captures + point.captures) / 2.,
                    copies_per_second: (first.copies + point.copies) / 2.,
                });
            }
        }
        self.first = Some(point);
        Evidence::Candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rolling::Config, SubmissionId};

    fn ms(t: u64) -> Duration {
        Duration::from_millis(t)
    }

    fn metrics() -> RollingMetrics {
        RollingMetrics::new(
            Config {
                window: ms(1000),
                capacity: 128,
            },
            1,
            ms(0),
        )
        .unwrap()
    }

    fn feed(m: &mut RollingMetrics, start: u64, count: u64, step: u64) {
        for i in 0..count {
            let id = start + i * step;
            let at = ms(id);
            let key = SubmissionId {
                generation: m.epoch,
                id,
            };
            assert!(m.source(m.epoch, at));
            assert!(m.submit(key, at, Kind::Real, Some(at)));
        }
    }

    fn report(c: &mut Calibration, m: &mut RollingMetrics, end: u64) -> Evidence {
        m.snapshot(ms(end)).unwrap();
        c.observe(m, ms(end), true)
    }

    #[test]
    fn overlapping_reports_do_not_reuse_boundary_or_replace_candidate() {
        let (mut c, mut m) = (Calibration::default(), metrics());
        feed(&mut m, 0, 51, 20);
        assert_eq!(report(&mut c, &mut m, 1000), Evidence::Candidate);
        assert_eq!(c.observe(&m, ms(1000), true), Evidence::Ignored);
        assert_eq!(c.observe(&m, ms(999), true), Evidence::Ignored);
        feed(&mut m, 1020, 22, 20);
        assert_eq!(report(&mut c, &mut m, 1450), Evidence::Overlap);
        feed(&mut m, 1460, 28, 20);
        let Evidence::Ready(r) = report(&mut c, &mut m, 2000) else {
            panic!()
        };
        assert_eq!((r.captures_per_second, r.copies_per_second), (50., 50.));
        assert_eq!((r.first_end, r.second_end), (ms(1000), ms(2000)));
    }

    #[test]
    fn changed_rate_gap_and_epoch_require_new_pairs() {
        let (mut c, mut m) = (Calibration::default(), metrics());
        for (start, count, step) in [(0, 50, 20), (1000, 25, 40), (2600, 25, 40)] {
            feed(&mut m, start, count, step);
            assert_eq!(report(&mut c, &mut m, start + 1000), Evidence::Candidate);
        }
        assert!(m.reset(2, ms(0)));
        feed(&mut m, 0, 25, 40);
        assert_eq!(report(&mut c, &mut m, 1000), Evidence::Candidate);
        feed(&mut m, 1100, 25, 40);
        assert!(matches!(report(&mut c, &mut m, 2100), Evidence::Ready(_)));
    }

    #[test]
    fn generated_work_or_unverified_off_invalidates_reference() {
        let (mut c, mut m) = (Calibration::default(), metrics());
        feed(&mut m, 0, 50, 20);
        assert_eq!(report(&mut c, &mut m, 1000), Evidence::Candidate);
        feed(&mut m, 1000, 50, 20);
        assert!(m.generated(
            SubmissionId {
                generation: 1,
                id: 7
            },
            ms(1200)
        ));
        assert_eq!(report(&mut c, &mut m, 2000), Evidence::Unavailable);
        feed(&mut m, 2000, 50, 20);
        assert_eq!(report(&mut c, &mut m, 3000), Evidence::Candidate);
        m.snapshot(ms(3100)).unwrap();
        assert_eq!(c.observe(&m, ms(3100), false), Evidence::Unavailable);
        feed(&mut m, 3100, 50, 20);
        assert_eq!(report(&mut c, &mut m, 4100), Evidence::Candidate);
    }
}
