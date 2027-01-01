//! Pure proposed capture governor. No X11/Wayland/GPU dependencies.
//! Times are monotonic ns relative to a new surface epoch; all calls are serialized.
//! A denied/busy poll never refreshes source watchdog. Doesn't schedule output.
const MS: u64 = 1_000_000;
const SECOND: u64 = 1_000 * MS;
const STATIC_AFTER: u64 = 250 * MS;
const PROBE_EVERY: u64 = SECOND;
const PROBE_FOR: u64 = 120 * MS;
const MIN_REST: u64 = MS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure { Normal, CaptureOverBudget }

pub struct CaptureGovernor {
    next: u64, active: Option<u64>,
    fastest: u64, slowest: u64,
    probe_at: u64, probe_until: u64,
    last_change: Option<u64>, periods: [u64; 9], len: usize, cursor: usize,
    costs: [u64; 9], cost_len: usize, cost_cursor: usize,
    estimated: Option<u64>, shrink_votes: u8,
    pressure: Pressure,
}

impl CaptureGovernor {
    /// refresh is a validated output/target hint, not a physical FPS measurement.
    /// 240 polls/s hard pilot cap; at 144/240 Hz only opt in when measured net gate
    /// allows it. A known source >120 Hz must report cap, not silently promise gain.
    pub fn new(now: u64, refresh_hz: u32) -> Self {
        let hz = refresh_hz.clamp(30, 240);
        let fastest = SECOND.div_ceil(u64::from(hz).saturating_mul(2).min(240));
        Self {next: now, active: None, fastest, slowest: SECOND.div_ceil(30),
            probe_at: now.saturating_add(PROBE_EVERY),
            probe_until: now.saturating_add(PROBE_FOR),
            last_change: None, periods: [0; 9], len: 0, cursor: 0,
            costs: [0; 9], cost_len: 0, cost_cursor: 0,
            estimated: None, shrink_votes: 0, pressure: Pressure::Normal}
    }
    pub fn next_due(&self) -> u64 { self.next }
    pub fn pressure(&self) -> Pressure { self.pressure }
    pub fn estimated_source_period(&self) -> Option<u64> { self.estimated }
    pub fn probe_cap_period(&self) -> u64 { self.fastest }

    /// Already due output gets priority over another full capture transfer.
    pub fn begin_if_output_not_due(&mut self, now: u64, output_due: bool) -> bool {
        !output_due && self.begin(now)
    }

    pub fn begin(&mut self, now: u64) -> bool {
        if self.active.is_some() || now < self.next { return false; }
        self.active = Some(now);
        // Probe periodically to recover after faster-source transitions.
        // No unbounded catch-up and no artificial frame credit.
        if now >= self.probe_at {
            self.probe_until = now.saturating_add(PROBE_FOR);
            self.probe_at = now.saturating_add(PROBE_EVERY);
        }
        true
    }

    /// changed_at is the observation timestamp, only provided for an independently
    /// verified distinct source image. Invalid/duplicate captures send None.
    /// Caller separately handles errors and watchdog/drop accounting.
    pub fn finish(&mut self, now: u64, changed_at: Option<u64>) -> bool {
        let Some(started) = self.active.take() else { return false };
        if now < started { return false; }
        // Every attempt consumes budget, including duplicates.
        self.costs[self.cost_cursor] = now - started;
        self.cost_cursor = (self.cost_cursor + 1) % self.costs.len();
        self.cost_len = (self.cost_len + 1).min(self.costs.len());

        // The static state clears estimator history; no long static pause enters rate.
        if self.last_change.is_some_and(|t| now.saturating_sub(t) >= STATIC_AFTER) {
            self.last_change = None; self.len = 0; self.cursor = 0;
            self.estimated = None; self.shrink_votes = 0;
        }
        if let Some(t) = changed_at.filter(|&t| started <= t && t <= now) {
            if let Some(prev) = self.last_change.filter(|&prev| prev < t) {
                let delta = t - prev;
                if delta < STATIC_AFTER {
                    self.periods[self.cursor] = delta;
                    self.cursor = (self.cursor + 1) % self.periods.len();
                    self.len = (self.len + 1).min(self.periods.len());
                    if self.len >= 5 {
                        let mut p = self.periods;
                        p[..self.len].sort_unstable();
                        // Third fastest at full history, robust against one short jitter
                        // interval, intentionally conservative under missed frames.
                        let candidate = p[self.len / 3];
                        match self.estimated {
                            None => self.estimated = Some(candidate),
                            Some(old) if candidate < old => {
                                self.estimated = Some(candidate); self.shrink_votes = 0;
                            }
                            Some(old) if candidate > old.saturating_mul(5)/4 => {
                                self.shrink_votes = self.shrink_votes.saturating_add(1);
                                // Need repeated evidence before polling slower.
                                if self.shrink_votes >= 8 {
                                    self.estimated = Some(candidate); self.shrink_votes = 0;
                                }
                            }
                            _ => self.shrink_votes = 0,
                        }
                    }
                }
            }
            if self.last_change.is_none_or(|prev| t > prev) { self.last_change = Some(t); }
        }
        let static_or_initial = self.last_change.is_none();
        let wanted = if now < self.probe_until {
            self.fastest
        } else if static_or_initial {
            self.slowest
        } else {
            // Conservative default until enough actually distinct frames.
            self.estimated.map_or(self.fastest, |p| p/2).clamp(self.fastest, self.slowest)
        };
        let mut c = self.costs;
        c[..self.cost_len].sort_unstable();
        let cost = c[self.cost_len - 1]; // conservative worst of nine attempts
        // Don't pretend to sustain source FPS under overload. Caller reports this
        // typed reason and applies the fail-open/net-gain policy. Keep probe/sampling
        // bounded while recovering; this limit may reduce actual observation rate.
        let need = cost.saturating_mul(2);
        self.pressure = if need > wanted { Pressure::CaptureOverBudget } else { Pressure::Normal };
        let period = wanted.max(need).max(self.fastest);
        // Absolute monotonic deadlines; if overrun or rate shift, skip missed
        // opportunities (strictly future + rest). No queued poll or catch-up burst.
        let minimum = now.saturating_add(MIN_REST);
        let diff = minimum.saturating_sub(self.next);
        let n = diff.div_ceil(period).max(1);
        self.next = self.next.saturating_add(n.saturating_mul(period)).max(minimum);
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn drive(source_hz: u64, refresh: u32) -> (CaptureGovernor, u64, u64) {
        let mut g = CaptureGovernor::new(0, refresh);
        let mut source = u64::MAX; let mut changed = 0; let mut attempts = 0;
        while g.next_due() < 5*SECOND {
            let at = g.next_due(); assert!(g.begin(at)); assert!(!g.begin(at));
            let done = at + MS/2; let id = (done*source_hz)/SECOND;
            let fresh = if id != source { source = id; changed+=1; Some(done) } else {None};
            attempts+=1; assert!(g.finish(done, fresh));
            assert!(g.next_due() >= done + MIN_REST);
        }
        (g, changed, attempts)
    }
    #[test] fn sources_30_60_120() {
        for hz in [30,60,120] {
            let (g, captures, attempts) = drive(hz, 120);
            assert!(captures >= hz*5 - 2, "{hz}: {captures}");
            assert!(attempts <= 5*240 + 1);
            if hz==30 { assert!(attempts < 500); }
            assert!(g.estimated_source_period().is_some());
        }
    }
    #[test] fn jitter_and_rate_increase_probe() {
        let mut g=CaptureGovernor::new(0,120);
        let mut last_id=None; let mut changes_after=0; let mut attempts=0;
        while g.next_due()<6*SECOND {
            let at=g.next_due();
            // Derive deterministic jitter on the *sampling completion*, not fake source.
            let done=at+MS/4+(attempts%4)*MS/4;
            assert!(g.begin(at));
            // First 3 seconds static-rate 30, then source cadence increases to 120.
            let id=if done<3*SECOND { done*30/SECOND }
                else { 90+(done-3*SECOND)*120/SECOND };
            let fresh=if last_id!=Some(id) {last_id=Some(id); if done>=4*SECOND {changes_after+=1;} Some(done)} else {None};
            g.finish(done,fresh);
            assert!(g.next_due()>=done+MIN_REST); attempts+=1;
        }
        // By the periodic probe, recovered fast observations without fabricated count.
        assert!(changes_after>=230, "{changes_after}");
    }
    #[test] fn output_due_is_not_blocked_by_capture() {
        let mut g=CaptureGovernor::new(0,120);
        assert!(!g.begin_if_output_not_due(10*MS,true));
        assert_eq!(g.next_due(),0);
        assert!(g.begin_if_output_not_due(10*MS,false));
    }
    #[test] fn no_catchup_after_late_sample() {
        let mut g = CaptureGovernor::new(0,120); assert!(g.begin(90*MS));
        assert!(g.finish(120*MS,Some(120*MS)));
        assert!(g.next_due() >= 121*MS);
        assert!(!g.begin(120*MS));
        assert_eq!(g.pressure(),Pressure::CaptureOverBudget);
    }
    #[test] fn duplicates_do_not_bias_and_static_resets() {
        let (mut g,_,_) = drive(30,120);
        let mut now = g.next_due();
        for _ in 0..100 { assert!(g.begin(now)); g.finish(now+MS,None); now=g.next_due(); }
        assert_eq!(g.estimated_source_period(),None);
        // Epoch change is a fresh governor, no stale pending deadline or sample.
        let g = CaptureGovernor::new(now,120);
        assert_eq!(g.next_due(),now); assert_eq!(g.estimated_source_period(),None);
    }
    #[test] fn malformed_and_focus_epoch() {
        let mut g=CaptureGovernor::new(0,60);
        assert!(g.begin(0)); assert!(g.finish(MS,Some(999*MS)));
        assert_eq!(g.last_change,None); assert!(!g.finish(2*MS,None));
        let g=CaptureGovernor::new(999*MS,60);
        assert_eq!(g.next_due(),999*MS);
    }
}
