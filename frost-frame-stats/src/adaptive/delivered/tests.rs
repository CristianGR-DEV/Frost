use super::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn clean() -> MeasuredBudget {
    MeasuredBudget {
        capture_p95: ms(3),
        copy_p95: ms(2),
        capture_to_copy_p95: ms(55),
        queue_p95: ms(1),
        pending_generated: 0,
        generation_attempts: 100,
        generation_deadline_misses: 2,
    }
}
fn setting(advice: Advice) -> Option<Setting> {
    match advice {
        Advice::Generate { mode, flow_percent } => Some(Setting { mode, flow_percent }),
        _ => None,
    }
}
fn sample(i: u64, applied: Option<Setting>, source: f64, copies: f64) -> Sample {
    Sample {
        at: ms(i * 250),
        applied,
        source_fps: Some(source),
        copies_fps: Some(copies),
        confirmed_fps: None,
        budget: Some(clean()),
        cut: false,
    }
}

#[test]
fn baseline_fifty_to_forty_base_is_ok_if_total_eighty_then_target_one_hundred() {
    let mut p = MaximizePolicy::new(Config::new(100, 144.)).unwrap();
    let mut applied = None;
    let mut saw_x2 = false;
    let mut saw_target = false;
    let mut profitable = false;
    for i in 0..=100 {
        let (source, copies) = match applied.map(|s: Setting| s.mode) {
            None => (50., 50.),
            Some(Mode::X2) => (40., 80.),
            Some(Mode::Adaptive { target_fps: 100 }) => (40., 100.),
            _ => panic!("unexpected mode"),
        };
        let d = p.update(sample(i, applied, source, copies));
        if matches!(d.advice, Advice::Generate { mode: Mode::X2, .. }) {
            saw_x2 = true;
        }
        if matches!(
            d.advice,
            Advice::Generate {
                mode: Mode::Adaptive { target_fps: 100 },
                ..
            }
        ) {
            saw_target = true;
        }
        if d.reason == Reason::Profitable && d.observed_fps == Some(100.) {
            profitable = true;
        }
        if applied.is_some() && d.reason == Reason::Profitable {
            assert_eq!(d.basis, Some(RateBasis::Copies));
            assert_eq!(d.baseline_fps, Some(50.));
        }
        applied = setting(d.advice);
    }
    assert!(saw_x2 && saw_target && profitable);
    assert_eq!(
        applied,
        Some(Setting {
            mode: Mode::Adaptive { target_fps: 100 },
            flow_percent: 100
        })
    );
}

#[test]
fn no_gain_falls_back_and_cooldown_prevents_thrashing() {
    let mut p = MaximizePolicy::new(Config::new(100, 144.)).unwrap();
    let mut applied = None;
    let mut trials = 0;
    let mut off_after_trial = false;
    for i in 0..=120 {
        let (source, copies) = if applied.is_none() {
            (50., 50.)
        } else {
            (40., 48.)
        };
        let d = p.update(sample(i, applied, source, copies));
        let next = setting(d.advice);
        if applied.is_none() && next.is_some() {
            trials += 1;
        }
        if applied.is_some() && next.is_none() {
            off_after_trial = true;
        }
        applied = next;
    }
    assert!(off_after_trial);
    assert!((1..=4).contains(&trials), "trials={trials}");
}

#[test]
fn expensive_trial_rolls_back_to_previous_profitable_mode() {
    let mut cfg = Config::new(100, 144.);
    cfg.preferred_flow = 50;
    let mut p = MaximizePolicy::new(cfg).unwrap();
    let mut active = None;
    let mut seen_adaptive = false;
    let mut rollback = None;
    for i in 0..=96 {
        let (source, copies) = match active.map(|a: Setting| a.mode) {
            None => (50., 50.),
            Some(Mode::X2) => (40., 80.),
            _ => {
                seen_adaptive = true;
                (36., 65.)
            }
        };
        let mut s = sample(i, active, source, copies);
        if matches!(active.map(|a| a.mode), Some(Mode::Adaptive { .. })) {
            s.budget.as_mut().unwrap().capture_to_copy_p95 = ms(125);
        }
        let d = p.update(s);
        let next = setting(d.advice);
        if seen_adaptive && matches!(next.map(|a| a.mode), Some(Mode::X2)) {
            rollback.get_or_insert(i);
        }
        if rollback.is_some_and(|at| i < at + 24) {
            assert_eq!(
                next,
                Some(Setting {
                    mode: Mode::X2,
                    flow_percent: 50
                })
            );
        }
        active = next;
    }
    assert!(seen_adaptive && rollback.is_some());
}

#[test]
fn comparison_uses_confirmed_only_when_both_complete_and_salient_source_floor() {
    let mut p = MaximizePolicy::new(Config::new(100, 144.)).unwrap();
    let mut active = None;
    for i in 0..=15 {
        let mut s = sample(
            i,
            active,
            if active.is_none() { 50. } else { 40. },
            if active.is_none() { 51. } else { 80. },
        );
        s.confirmed_fps = Some(if active.is_none() { 49. } else { 76. });
        let d = p.update(s);
        active = setting(d.advice);
        if i > 5 {
            assert_eq!(d.basis, Some(RateBasis::Confirmed));
        }
    }
    let mut s = sample(16, active, 40., 81.);
    s.confirmed_fps = None;
    let d = p.update(s);
    assert_eq!(d.basis, Some(RateBasis::Copies));
    assert!((d.baseline_fps.unwrap() - 51.).abs() < 1e-8);
    let d = p.update(sample(17, active, 25., 90.));
    assert_eq!(d.reason, Reason::SourceFloor);
    assert_eq!(d.advice, Advice::Passthrough);
}

#[test]
fn target_already_met_cold_missing_and_cut_recalibrate() {
    let mut p = MaximizePolicy::new(Config::new(60, 144.)).unwrap();
    for i in 0..=24 {
        assert_eq!(
            p.update(sample(i, None, 65., 65.)).advice,
            Advice::Passthrough
        );
    }
    assert_eq!(p.last_decision.reason, Reason::TargetAlreadyMet);
    let mut p = MaximizePolicy::new(Config::new(100, 144.)).unwrap();
    for i in 0..24 {
        let mut s = sample(i, None, 50., 50.);
        s.budget = None;
        assert_eq!(p.update(s).advice, Advice::Passthrough);
    }
    let mut s = sample(24, None, 50., 50.);
    s.cut = true;
    assert_eq!(p.update(s).reason, Reason::Recalibrate);
    for i in 25..35 {
        assert_eq!(
            p.update(sample(i, None, 40., 40.)).advice,
            Advice::Passthrough
        );
    }
}

#[test]
fn budget_misses_block_upgrade_without_absolute_utilization_cutoff() {
    let mut p = MaximizePolicy::new(Config::new(100, 144.)).unwrap();
    let mut active = None;
    for i in 0..=120 {
        let (source, copies) = if active.is_none() {
            (50., 50.)
        } else {
            (40., 80.)
        };
        let mut s = sample(i, active, source, copies);
        if active.is_some() {
            let b = s.budget.as_mut().unwrap();
            b.generation_deadline_misses = 30;
            b.capture_p95 = ms(23);
        }
        let d = p.update(s);
        active = setting(d.advice);
        if i >= 24 {
            assert_eq!(
                active,
                Some(Setting {
                    mode: Mode::X2,
                    flow_percent: 50
                })
            );
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Simulation {
    originals: Vec<(Duration, Duration)>,
    generated: usize,
    missed: usize,
    late_results: usize,
    max_jobs: usize,
}

// Model the pipeline contract, not GPU behavior: source frames arrive at 30Hz
// with 3-25ms acquisition cost. Synth jobs are optional, single-flight, and
// their completion can be late even with an optimistic budget estimate. The
// presentation clock never waits for a synth completion. Compare the original
// timestamps byte-for-byte with the same planner without any synth jobs.
fn simulate_deadlines(generate: bool) -> Simulation {
    use crate::{
        cadence::{Config, Planner},
        Kind,
    };
    use std::collections::BTreeSet;
    let mut planner = Planner::new(Config {
        mode: Mode::X2,
        refresh_hz: 60,
        min_source_fps: 16,
        delay: ms(80),
        capacity: 16,
    })
    .unwrap();
    let source_at = |i: u64| Duration::from_nanos(i * 1_000_000_000 / 30);
    let costs = [3, 6, 9, 13, 17, 25, 20, 13, 8, 4];
    // Deliberately arbitrary busy samples only drive simulated computation cost,
    // not a hard percentage cutoff. Even 95 may finish before a deadline.
    let busy = [95, 30, 93, 50, 44, 12, 95, 5, 50, 93];
    let mut job: Option<(Duration, Duration)> = None; // (slot deadline,actual finish)
    let mut next = 0u64;
    let mut result = Simulation {
        originals: Vec::new(),
        generated: 0,
        missed: 0,
        late_results: 0,
        max_jobs: 0,
    };
    let mut delivered = BTreeSet::new();
    for tick in 0..10300 {
        let now = ms(tick);
        if job.is_some_and(|(due, done)| done <= now && done > due) {
            job = None;
            result.late_results += 1;
        }
        while next <= 300 && source_at(next) + ms(costs[next as usize % costs.len()]) <= now {
            let at = source_at(next);
            assert!(planner.push(at, false));
            if generate && next > 0 && job.is_none() {
                if let Some(slot) = planner
                    .queued()
                    .find(|s| s.kind == Kind::Generated && s.right == at)
                {
                    let b = busy[next as usize % busy.len()];
                    let predicted = ms(5 + b / 10);
                    // Reserve observed 3ms copy margin. Admission here is only
                    // a fixture, not a second production GPU budget API.
                    if now + predicted + ms(3) <= slot.due {
                        // Some GPU samples under-estimate actual contention; a
                        // late completion must be ignored, never caught up.
                        let actual = if next.is_multiple_of(11) {
                            ms(75)
                        } else {
                            ms(3 + b / 5)
                        };
                        job = Some((slot.due, now + actual));
                        result.max_jobs = result.max_jobs.max(1);
                    }
                }
            }
            next += 1;
        }
        if let Some(slot) = planner.poll(now) {
            assert!(now >= slot.due && now - slot.due < ms(1));
            match slot.kind {
                Kind::Real => result.originals.push((slot.left, now)),
                Kind::Generated => {
                    if job.is_some_and(|(due, done)| due == slot.due && done <= slot.due) {
                        assert!(delivered.insert(slot.due));
                        result.generated += 1;
                        job = None;
                    } else {
                        result.missed += 1;
                    }
                }
            }
        }
        assert!(planner.pending() <= 16);
    }
    assert!(job.is_none());
    result
}

#[test]
fn skipped_and_late_synth_never_delay_originals_in_variable_budget_model() {
    let baseline = simulate_deadlines(false);
    let active = simulate_deadlines(true);
    assert_eq!(baseline.originals, active.originals);
    assert_eq!(active.originals.len(), 301);
    assert!(active.generated > 100 && active.missed > 0 && active.late_results > 0);
    assert_eq!(active.max_jobs, 1);
    eprintln!("30Hz with variable acquisition/GPU cost: {} originals, {} timely generated, {} missing/late slots, {} discarded late completions",active.originals.len(),active.generated,active.missed,active.late_results);
}

#[test]
fn baseline_age_and_scene_cut_require_new_off_reference() {
    let mut cfg = Config::new(100, 144.);
    cfg.baseline_max_age = Duration::from_secs(10);
    cfg.preferred_flow = 50;
    let mut p = MaximizePolicy::new(cfg).unwrap();
    let mut active = None;
    let mut expired = false;
    for i in 0..=100 {
        let (source, copies) = if active.is_none() {
            if expired {
                (65., 65.)
            } else {
                (50., 50.)
            }
        } else if expired {
            (53., 100.)
        } else {
            (40., 80.)
        };
        let d = p.update(sample(i, active, source, copies));
        if d.reason == Reason::Recalibrate {
            expired = true;
            assert_eq!(d.advice, Advice::Passthrough);
        }
        if expired && d.reason == Reason::Profitable {
            assert!((d.baseline_fps.unwrap() - 65.).abs() < 1e-8);
        }
        active = setting(d.advice);
    }
    assert!(expired);
}

#[test]
fn previously_proven_lower_flow_recovers_from_congested_quality() {
    let mut p = MaximizePolicy::new(Config::new(100, 144.)).unwrap();
    let mut active = None;
    let mut highest_proven = false;
    let mut rolled_back = false;
    for i in 0..=140 {
        let (source, copies) = match active.map(|a: Setting| a.mode) {
            None => (50., 50.),
            Some(Mode::X2) => (40., 80.),
            _ => (40., 100.),
        };
        let mut s = sample(i, active, source, copies);
        // Wait until 100% flow has actually proven itself, then change load.
        if highest_proven && active.is_some_and(|a| a.flow_percent == 100) {
            s.budget.as_mut().unwrap().capture_to_copy_p95 = ms(150);
        }
        let d = p.update(s);
        if d.reason == Reason::Profitable && active.is_some_and(|a| a.flow_percent == 100) {
            highest_proven = true;
        }
        let next = setting(d.advice);
        if highest_proven
            && active.is_some_and(|a| a.flow_percent == 100)
            && next.is_some_and(|a| a.flow_percent == 75)
        {
            rolled_back = true;
        }
        active = next;
    }
    assert!(highest_proven && rolled_back);
}

#[test]
fn off_does_not_calibrate_on_depressed_or_inflated_copy_rates() {
    for copies in [20., 90.] {
        for confirmed in [None, Some(18.)] {
            let mut p = MaximizePolicy::new(Config::new(120, 144.)).unwrap();
            for i in 0..=24 {
                let mut s = sample(i, None, 60., copies);
                s.confirmed_fps = confirmed;
                let d = p.update(s);
                assert_eq!(d.advice, Advice::Passthrough);
                assert!(d.baseline_fps.is_none());
            }
            assert!((25..=50).any(|i| p.update(sample(i, None, 60., 60.)).reason == Reason::Trial));
        }
    }
}
