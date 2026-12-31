use super::*;
fn ms(t: u64) -> Duration {
    Duration::from_millis(t)
}
fn sample(i: u64) -> Sample {
    Sample {
        at: ms(i * 250),
        source_fps: 30.,
        refresh_hz: 60.,
        cut: false,
        costs: Some(Costs {
            gpu: ms(2),
            capture: ms(1),
            present: ms(1),
            queue: Duration::ZERO,
        }),
        memory: Some(Memory {
            used_bytes: 500,
            budget_bytes: 1000,
        }),
    }
}
fn hint(mode: Mode, flow_percent: u8) -> Advice {
    Advice::Generate { mode, flow_percent }
}
fn stable(profile: Profile) -> Policy {
    let mut p = Policy::new(profile);
    for i in 0..=48 {
        p.update(sample(i));
    }
    p
}

#[test]
fn thirty_to_sixty_profiles_and_cooldown() {
    for profile in [Profile::Performance, Profile::Quality] {
        let mut p = Policy::new(profile);
        let mut changes = Vec::new();
        let mut old = Advice::Passthrough;
        for i in 0..=80 {
            let a = p.update(sample(i));
            if a != old {
                changes.push(i);
                old = a;
            }
        }
        if profile == Profile::Quality {
            assert_eq!(changes, [8, 20, 32]);
            assert_eq!(old, hint(Mode::X2, 100));
        } else {
            assert_eq!(changes, [8, 20]);
            assert_eq!(old, hint(Mode::X2, 50));
        }
    }
}

#[test]
fn forty_to_144_congestion_and_recovery() {
    let mut p = Policy::new(Profile::Performance);
    for i in 0..=160 {
        let mut s = sample(i);
        s.source_fps = 40.;
        s.refresh_hz = 144.;
        if (52..=80).contains(&i) {
            s.costs.as_mut().unwrap().gpu = ms(14);
        }
        let a = p.update(s);
        if (44..52).contains(&i) || i >= 132 {
            assert_eq!(a, hint(Mode::X4, 50));
        }
        if (52..92).contains(&i) {
            assert_eq!(a, Advice::Passthrough);
        }
    }
}

#[test]
fn source_loss_cut_and_clock() {
    let mut p = stable(Profile::Quality);
    for i in 49..=100 {
        let mut s = sample(i);
        if i <= 60 {
            s.source_fps = 15.;
        }
        let a = p.update(s);
        if i < 72 {
            assert_eq!(a, Advice::Passthrough);
        }
        if i == 72 {
            assert_eq!(a, hint(Mode::X2, 50));
        }
    }
    let mut s = sample(101);
    s.source_fps = 25.;
    assert_eq!(p.update(s), Advice::Passthrough);
    for i in 102..125 {
        assert_eq!(p.update(sample(i)), Advice::Passthrough);
    }
    p.update(sample(125));
    assert!(matches!(p.last_advice, Advice::Generate { .. }));
    let mut cut = sample(0);
    cut.cut = true;
    assert_eq!(p.update(cut), Advice::Passthrough);
    for _ in 0..100 {
        assert_eq!(p.update(sample(1)), Advice::Passthrough);
    }
    assert_eq!(p.update(sample(20)), Advice::Passthrough);
}

#[test]
fn jitter_and_spike_do_not_thrash() {
    let mut p = stable(Profile::Quality);
    let mut transitions = 0;
    let mut old = p.last_advice;
    for i in 49..=248 {
        let mut s = sample(i);
        s.source_fps = if i % 2 == 0 { 29.4 } else { 30.6 };
        s.costs.as_mut().unwrap().gpu = ms(if i % 2 == 0 { 9 } else { 10 });
        if i == 90 {
            s.costs.as_mut().unwrap().queue = ms(7);
            s.costs.as_mut().unwrap().gpu = ms(2);
        }
        let a = p.update(s);
        if old != a {
            transitions += 1;
            old = a;
        }
        if i == 90 || i == 91 {
            assert_eq!(a, Advice::Skip);
            assert_eq!(p.update(sample(88)), Advice::Skip);
        } else {
            assert_eq!(a, hint(Mode::X2, 100));
        }
    }
    assert_eq!(transitions, 2);
}

#[test]
fn sustained_queue_and_missing_data() {
    let mut p = stable(Profile::Quality);
    for i in 49..=58 {
        let mut s = sample(i);
        s.costs.as_mut().unwrap().queue = ms(8);
        let a = p.update(s);
        assert_eq!(
            a,
            if i < 57 {
                Advice::Skip
            } else {
                Advice::Passthrough
            }
        );
    }
    for case in 0..7 {
        let mut p = stable(Profile::Quality);
        let mut s = sample(49);
        match case {
            0 => s.costs = None,
            1 => s.costs.as_mut().unwrap().gpu = Duration::ZERO,
            2 => s.source_fps = f64::NAN,
            3 => s.refresh_hz = f64::INFINITY,
            4 => s.memory.as_mut().unwrap().budget_bytes = 0,
            5 => s.memory.as_mut().unwrap().used_bytes = 950,
            _ => s.refresh_hz = 120.,
        }
        assert_eq!(p.update(s), Advice::Passthrough);
    }
    let mut p = stable(Profile::Quality);
    for i in 49..100 {
        let mut s = sample(i);
        s.memory = None;
        assert_eq!(p.update(s), hint(Mode::X2, 50));
    }
}

#[test]
fn increasing_cost_never_raises_recommendation() {
    for profile in [Profile::Performance, Profile::Quality] {
        for axis in 0..5 {
            let mut previous = (5, 100);
            for step in 0..=20 {
                let mut p = Policy::new(profile);
                for i in 0..=60 {
                    let mut s = sample(i);
                    s.source_fps = 40.;
                    s.refresh_hz = 144.;
                    let c = s.costs.as_mut().unwrap();
                    let delta = Duration::from_micros(500 * step);
                    match axis {
                        0 => c.gpu += delta,
                        1 => c.capture += delta,
                        2 => c.present += delta,
                        3 => c.queue += delta,
                        _ => s.memory.as_mut().unwrap().used_bytes = step * 50,
                    }
                    p.update(s);
                }
                let rank = if p.level == 0 {
                    (0, 0)
                } else {
                    p.steps[p.level - 1]
                };
                assert!(rank <= previous);
                previous = rank;
            }
        }
    }
}

#[test]
fn overload_only_when_generation_is_active() {
    let mut p = Policy::new(Profile::Performance);
    let mut active = false;
    let mut attempts = Vec::new();
    for i in 0..=240 {
        let mut s = sample(i);
        if active {
            s.costs.as_mut().unwrap().gpu = ms(20);
        }
        active = matches!(p.update(s), Advice::Generate { .. });
        if active {
            attempts.push(i);
        }
    }
    // 60 s de reloj artificial. Cada fallo inmediato añade 6, 12 o 24 s.
    assert_eq!(attempts, [8, 33, 82, 179]);
}
