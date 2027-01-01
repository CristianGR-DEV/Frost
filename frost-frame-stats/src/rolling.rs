//! Bounded, independent rolling HUD statistics. All timestamps are offsets from
//! one monotonic origin per epoch. Instrument actual capture, synthesis, submission
//! and compositor feedback; a predicted/planned slot is none of these things.
//!
//! A snapshot covers `[max(epoch_start, now - window), now]`. Presentation counts
//! are attributed to the submission's window (including late feedback); they are
//! **confirmed submissions per second**, not a measurement of every panel refresh.
//! Feedback/latency coverage is explicit. `None` means unavailable, never zero.
//! Keep one instance per target. Reset on pause/resume, target replacement or a
//! new session epoch. Methods do not allocate after construction; snapshot sorts
//! reusable scratch storage and is intended for a HUD/telemetry cadence, not every
//! frame. The tracker performs no I/O, synchronization or thread creation.

pub mod reference;

use crate::{Feedback, Kind, SubmissionId};
use std::{collections::VecDeque, time::Duration};

const MAX_SAMPLES: usize = 8192;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub window: Duration,
    /// Maximum records **per stream**. Choose for maximum expected event rate
    /// over the window; saturated history is marked incomplete until it ages out.
    pub capacity: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Rate {
    /// Retained event count. A lower bound if `complete` is false.
    pub count: usize,
    pub per_second: Option<f64>,
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Percentiles {
    pub samples: usize,
    /// Nearest-rank percentiles. Absent for an empty or truncated sample set.
    pub p50: Option<Duration>,
    pub p95: Option<Duration>,
    pub p99: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Pacing {
    pub gaps: Percentiles,
    /// Reciprocal of the mean of the slowest ceil(1%) observed frame intervals.
    /// For very short histories this is descriptive only; see `gaps.samples`.
    pub one_percent_low_fps: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Latency {
    /// Missing capture timestamps are not treated as zero latency.
    pub missing: usize,
    pub samples: Percentiles,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FeedbackCoverage {
    pub confirmed: usize,
    pub discarded: usize,
    pub lost: usize,
    pub pending: usize,
    /// All in-window submissions have an actual presented/discarded response.
    /// False if history was truncated, there are no submissions, or any result
    /// is absent/lost. Confirmed rate can still be a partial lower bound.
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropStage {
    /// Captures explicitly known to have been overwritten/rejected. Identical
    /// frames or guessed gaps are not capture losses.
    Capture,
    Planner,
    Renderer,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Drops {
    pub capture: u64,
    pub planner: u64,
    pub renderer: u64,
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub span: Duration,
    pub source: Rate,
    /// Intermediates actually synthesized, irrespective of later submission.
    pub generated: Rate,
    pub real_submitted: Rate,
    pub generated_submitted: Rate,
    pub submitted: Rate,
    /// GPU-only timestamp measurements per dispatch/lote, not CPU wall time.
    pub gpu_time: Percentiles,
    /// Lower bound with partial feedback; absent if no presentation/discard
    /// feedback was received or the submission history is truncated.
    pub confirmed: Rate,
    pub feedback: FeedbackCoverage,
    pub drops: Drops,
    /// Latest measured queue depth in the snapshot window, not a sum.
    pub backlog: Option<usize>,
    pub source_pacing: Pacing,
    pub submission_pacing: Pacing,
    /// Uses actual presentation timestamps, sorted despite feedback arrival
    /// order. Not estimated from planned targets. Suppressed for partial feedback.
    pub confirmed_pacing: Pacing,
    pub capture_to_submit: Latency,
    /// Original-only latency; generated frames have a different source
    /// timestamp and must not hide a regression in the real capture path.
    pub real_capture_to_submit: Latency,
    pub capture_to_confirmed: Latency,
}

struct Ring<T> {
    events: VecDeque<(Duration, T)>,
    capacity: usize,
    // Last evicted timestamp owing to capacity, not ordinary time pruning.
    evicted: Option<Duration>,
    last: Option<Duration>,
}
impl<T> Ring<T> {
    fn new(capacity: usize) -> Self {
        Self {
            events: VecDeque::with_capacity(capacity),
            capacity,
            evicted: None,
            last: None,
        }
    }
    fn push(&mut self, at: Duration, value: T) {
        if self.events.len() == self.capacity {
            self.evicted = self.events.pop_front().map(|(t, _)| t);
        }
        self.events.push_back((at, value));
        self.last = Some(at);
    }
    fn trim(&mut self, before: Duration) {
        while self.events.front().is_some_and(|(t, _)| *t < before) {
            self.events.pop_front();
        }
        if self.evicted.is_some_and(|t| t < before) {
            self.evicted = None;
        }
    }
    fn clear(&mut self) {
        self.events.clear();
        self.evicted = None;
        self.last = None;
    }
    fn complete(&self) -> bool {
        self.evicted.is_none()
    }
}
#[derive(Clone, Copy)]
enum ResultState {
    Feedback(Feedback),
    Lost,
}
struct Submitted {
    id: u64,
    kind: Kind,
    capture: Option<Duration>,
    result: Option<ResultState>,
}

/// Inputs are serialized by the pipeline owner. All streams are monotonic
/// independently; same-timestamp generated/submitted events are valid if their
/// IDs differ. Repeated IDs are rejected while retained. The producer must use
/// unique IDs per epoch, never retry forgotten events. Feedback can arrive in
/// any order, but forgotten submission IDs cannot be confirmed retroactively.
pub struct RollingMetrics {
    config: Config,
    epoch: u64,
    start: Duration,
    floor: Duration,
    snapshot_at: Duration,
    source: Ring<()>,
    generated: Ring<u64>,
    submitted: Ring<Submitted>,
    drops: Ring<(DropStage, u64)>,
    gpu: Ring<Duration>,
    backlog: Option<(Duration, usize)>,
    // At most capacity entries; reusable, no per-frame allocation.
    scratch: Vec<Duration>,
    presentation: Vec<Duration>,
}

impl RollingMetrics {
    pub fn new(config: Config, epoch: u64, start: Duration) -> Option<Self> {
        if config.window.is_zero() || !(2..=MAX_SAMPLES).contains(&config.capacity) {
            return None;
        }
        let cap = config.capacity;
        Some(Self {
            config,
            epoch,
            start,
            floor: start,
            snapshot_at: start,
            source: Ring::new(cap),
            generated: Ring::new(cap),
            submitted: Ring::new(cap),
            drops: Ring::new(cap),
            gpu: Ring::new(cap),
            backlog: None,
            scratch: Vec::with_capacity(cap),
            presentation: Vec::with_capacity(cap),
        })
    }

    /// New epoch resets all pending feedback and histories; keeps allocations.
    pub fn reset(&mut self, epoch: u64, start: Duration) -> bool {
        if epoch <= self.epoch {
            return false;
        }
        self.epoch = epoch;
        self.start = start;
        self.floor = start;
        self.snapshot_at = start;
        self.source.clear();
        self.generated.clear();
        self.submitted.clear();
        self.drops.clear();
        self.gpu.clear();
        self.backlog = None;
        self.scratch.clear();
        self.presentation.clear();
        true
    }

    fn accepts(&self, epoch: u64, at: Duration, last: Option<Duration>) -> bool {
        epoch == self.epoch && at >= self.floor && last.is_none_or(|t| at >= t)
    }

    /// Record a distinct captured source; timestamps must increase strictly.
    pub fn source(&mut self, epoch: u64, at: Duration) -> bool {
        if !self.accepts(epoch, at, self.source.last) || self.source.last == Some(at) {
            return false;
        }
        self.source.push(at, ());
        true
    }

    /// Record every successfully synthesized intermediate before submission.
    /// Skipped/cut frames and a copied original are not generated frames.
    pub fn generated(&mut self, key: SubmissionId, at: Duration) -> bool {
        if !self.accepts(key.generation, at, self.generated.last)
            || self.generated.events.iter().any(|(_, id)| *id == key.id)
        {
            return false;
        }
        self.generated.push(at, key.id);
        true
    }

    /// Record an actual successful submission. For a generated image, `capture`
    /// is the time the newest input required for generation was captured. A
    /// missing timestamp intentionally yields no capture-to-* latency sample.
    pub fn submit(
        &mut self,
        key: SubmissionId,
        at: Duration,
        kind: Kind,
        capture: Option<Duration>,
    ) -> bool {
        if !self.accepts(key.generation, at, self.submitted.last)
            || capture.is_some_and(|t| t < self.start || t > at)
            || self.submitted.events.iter().any(|(_, s)| s.id == key.id)
        {
            return false;
        }
        self.submitted.push(
            at,
            Submitted {
                id: key.id,
                kind,
                capture,
                result: None,
            },
        );
        true
    }

    /// Explicit compositor outcome, with actual presentation time. Reject
    /// duplicated, stale, and physically impossible (before submit) feedback.
    pub fn feedback(&mut self, key: SubmissionId, feedback: Feedback) -> bool {
        self.result(key, ResultState::Feedback(feedback))
    }

    /// Backend irreversibly lost the response; this is *not* a compositor drop.
    pub fn feedback_lost(&mut self, key: SubmissionId) -> bool {
        self.result(key, ResultState::Lost)
    }

    fn result(&mut self, key: SubmissionId, result: ResultState) -> bool {
        if key.generation != self.epoch {
            return false;
        }
        let Some((at, entry)) = self
            .submitted
            .events
            .iter_mut()
            .find(|(_, s)| s.id == key.id)
        else {
            return false;
        };
        if entry.result.is_some()
            || matches!(result, ResultState::Feedback(Feedback::Presented(t)) if t < *at)
        {
            return false;
        }
        entry.result = Some(result);
        true
    }

    pub fn dropped(&mut self, epoch: u64, at: Duration, stage: DropStage, count: u64) -> bool {
        if count == 0 || !self.accepts(epoch, at, self.drops.last) {
            return false;
        }
        self.drops.push(at, (stage, count));
        true
    }

    /// Record the measured GPU duration of a completed dispatch or batch.
    /// Do not supply CPU elapsed time or a guessed GPU cost. Zero is valid for
    /// a timestamp query whose clock granularity cannot resolve the operation.
    pub fn gpu_time(&mut self, epoch: u64, at: Duration, measured: Duration) -> bool {
        if !self.accepts(epoch, at, self.gpu.last) {
            return false;
        }
        self.gpu.push(at, measured);
        true
    }

    /// Set an observed queue depth. Unlike rates, this gauge ages out.
    pub fn backlog(&mut self, epoch: u64, at: Duration, depth: usize) -> bool {
        if !self.accepts(epoch, at, self.backlog.map(|b| b.0)) {
            return false;
        }
        self.backlog = Some((at, depth));
        true
    }

    /// No snapshot for a backwards clock or a time predating recorded events.
    /// Missing feedback remains explicit, even when some submissions responded.
    pub fn snapshot(&mut self, now: Duration) -> Option<Snapshot> {
        if now < self.snapshot_at
            || [
                self.source.last,
                self.generated.last,
                self.submitted.last,
                self.drops.last,
                self.gpu.last,
                self.backlog.map(|b| b.0),
            ]
            .into_iter()
            .flatten()
            .any(|at| at > now)
            || self.submitted.events.iter().any(|(_, s)| {
                matches!(s.result,
                Some(ResultState::Feedback(Feedback::Presented(t))) if t > now)
            })
        {
            return None;
        }
        self.snapshot_at = now;
        self.floor = now.saturating_sub(self.config.window).max(self.start);
        self.source.trim(self.floor);
        self.generated.trim(self.floor);
        self.submitted.trim(self.floor);
        self.drops.trim(self.floor);
        self.gpu.trim(self.floor);
        let span = now - self.floor;
        let rate = |count: usize, complete: bool| Rate {
            count,
            complete,
            per_second: (complete && !span.is_zero()).then(|| count as f64 / span.as_secs_f64()),
        };
        let mut out = Snapshot {
            span,
            source: rate(self.source.events.len(), self.source.complete()),
            generated: rate(self.generated.events.len(), self.generated.complete()),
            submitted: rate(self.submitted.events.len(), self.submitted.complete()),
            backlog: self
                .backlog
                .filter(|(at, _)| *at >= self.floor)
                .map(|(_, n)| n),
            ..Snapshot::default()
        };
        let mut real = 0;
        let mut c = FeedbackCoverage::default();
        self.presentation.clear();
        for (_, entry) in &self.submitted.events {
            real += usize::from(entry.kind == Kind::Real);
            match entry.result {
                Some(ResultState::Feedback(Feedback::Presented(t))) => {
                    c.confirmed += 1;
                    self.presentation.push(t);
                }
                Some(ResultState::Feedback(Feedback::Discarded)) => c.discarded += 1,
                Some(ResultState::Lost) => c.lost += 1,
                None => c.pending += 1,
            }
        }
        c.complete = self.submitted.complete()
            && !self.submitted.events.is_empty()
            && c.pending == 0
            && c.lost == 0;
        out.feedback = c;
        out.real_submitted = rate(real, self.submitted.complete());
        out.generated_submitted = rate(out.submitted.count - real, self.submitted.complete());
        out.confirmed = rate(
            c.confirmed,
            self.submitted.complete() && c.confirmed + c.discarded > 0,
        );
        // Complete indicates exact coverage even though a partial lower-bound
        // rate may still be useful alongside pending/lost feedback counts.
        out.confirmed.complete = c.complete;
        out.drops.complete = self.drops.complete();
        for (_, (stage, n)) in &self.drops.events {
            let dest = match stage {
                DropStage::Capture => &mut out.drops.capture,
                DropStage::Planner => &mut out.drops.planner,
                DropStage::Renderer => &mut out.drops.renderer,
            };
            *dest = dest.saturating_add(*n);
        }
        out.source_pacing = pacing(
            self.source.events.iter().map(|(at, _)| *at),
            self.source.complete(),
            &mut self.scratch,
        );
        out.submission_pacing = pacing(
            self.submitted.events.iter().map(|(at, _)| *at),
            self.submitted.complete(),
            &mut self.scratch,
        );
        self.presentation.sort_unstable();
        out.confirmed_pacing = pacing(
            self.presentation.iter().copied(),
            c.complete,
            &mut self.scratch,
        );
        self.scratch.clear();
        for (at, entry) in &self.submitted.events {
            if let Some(t) = entry.capture {
                self.scratch.push(*at - t);
            }
        }
        out.capture_to_submit.missing = out.submitted.count - self.scratch.len();
        out.capture_to_submit.samples = percentiles(&mut self.scratch, self.submitted.complete());
        self.scratch.clear();
        for (at, entry) in &self.submitted.events {
            if entry.kind == Kind::Real {
                if let Some(t) = entry.capture {
                    self.scratch.push(*at - t);
                }
            }
        }
        out.real_capture_to_submit.missing = out.real_submitted.count - self.scratch.len();
        out.real_capture_to_submit.samples =
            percentiles(&mut self.scratch, self.submitted.complete());
        self.scratch.clear();
        for (_, entry) in &self.submitted.events {
            if let (Some(t), Some(ResultState::Feedback(Feedback::Presented(p)))) =
                (entry.capture, entry.result)
            {
                self.scratch.push(p - t);
            }
        }
        out.capture_to_confirmed.missing = c.confirmed - self.scratch.len();
        out.capture_to_confirmed.samples =
            percentiles(&mut self.scratch, self.submitted.complete());
        self.scratch.clear();
        self.scratch
            .extend(self.gpu.events.iter().map(|(_, measured)| *measured));
        out.gpu_time = percentiles(&mut self.scratch, self.gpu.complete());
        Some(out)
    }
}

fn percentiles(samples: &mut [Duration], complete: bool) -> Percentiles {
    let n = samples.len();
    if n == 0 || !complete {
        return Percentiles {
            samples: n,
            ..Percentiles::default()
        };
    }
    samples.sort_unstable();
    let rank = |p: usize| Some(samples[(n * p).div_ceil(100) - 1]);
    Percentiles {
        samples: n,
        p50: rank(50),
        p95: rank(95),
        p99: rank(99),
    }
}

fn pacing(
    times: impl Iterator<Item = Duration>,
    complete: bool,
    scratch: &mut Vec<Duration>,
) -> Pacing {
    scratch.clear();
    let mut previous = None;
    for t in times {
        if let Some(p) = previous {
            scratch.push(t - p);
        }
        previous = Some(t);
    }
    let gaps = percentiles(scratch, complete);
    let n = scratch.len();
    let one_percent_low_fps = if n > 0 && complete {
        let count = n.div_ceil(100);
        let mean = scratch[n - count..]
            .iter()
            .map(Duration::as_secs_f64)
            .sum::<f64>()
            / count as f64;
        (mean > 0.0).then(|| mean.recip())
    } else {
        None
    };
    Pacing {
        gaps,
        one_percent_low_fps,
    }
}

#[cfg(test)]
mod tests;
