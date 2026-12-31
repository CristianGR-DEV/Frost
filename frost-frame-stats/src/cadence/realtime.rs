use super::{temporal::Source, *};
fn ms(t: u64) -> Duration {
    Duration::from_millis(t)
}
fn planner(target: u32) -> Planner {
    Planner::new(Config {
        mode: Mode::Adaptive { target_fps: target },
        refresh_hz: 144,
        min_source_fps: 16,
        delay: ms(60),
        capacity: 16,
    })
    .unwrap()
}

// Diez segundos de fuente más el retardo. El reloj artificial consulta
// cada milisegundo. Los tiempos de entrada no se redondean al reloj.
fn run(times: Vec<Duration>, target: u32, refresh: (u32, u32), expected: usize, busy: bool) {
    let mut p = planner(target);
    assert!(p.set_refresh_ratio(refresh.0, refresh.1));
    let ceiling = target.min(refresh.0.div_ceil(refresh.1)) as usize;
    let mut next = 0;
    let mut due = Vec::new();
    let mut last_real = None;
    let mut pairs = std::collections::BTreeSet::new();
    for tick in 0..10060 {
        let now = ms(tick);
        while next < times.len() && times[next] <= now {
            assert!(p.push(times[next], false));
            next += 1;
        }
        let ready = !busy || !(3000..3500).contains(&tick);
        let Some(slot) = p.poll_ready(now, ready) else {
            continue;
        };
        assert!(ready);
        assert!(now - slot.due < ms(1));
        assert!(now - slot.left <= ms(123));
        assert!(due.last() < Some(&slot.due));
        if due.len() >= ceiling {
            assert!(slot.due - due[due.len() - ceiling] >= ms(1000));
        }
        // El índice de rejilla incluye los turnos perdidos por GPU ocupada.
        let index = due.len() as u128 + p.counts().dropped as u128;
        let rate = (refresh.0 as u128).min(target as u128 * refresh.1 as u128);
        let ideal_ns = index * SECOND * refresh.1 as u128 / rate;
        assert_eq!((slot.due - ms(60)).as_nanos(), ideal_ns);
        due.push(slot.due);
        let lookup = |at| Source {
            id: times.binary_search(&at).unwrap() as u64,
            at,
        };
        let a = lookup(slot.left);
        let b = lookup(slot.right);
        let req = p.request(slot, a, Some(b)).unwrap();
        assert_eq!(req.target, slot.due);
        assert!(pairs.insert((req.left_id, req.right_id, req.numerator)));
        if let Some(id) = req.right_id {
            assert_eq!(id, a.id + 1);
            assert!(req.numerator > 0 && req.numerator < req.denominator);
            assert_eq!(req.denominator as u128, (b.at - a.at).as_nanos());
            assert_eq!(
                a.at + Duration::from_nanos(req.numerator) + ms(60),
                req.target
            );
        } else {
            assert!(last_real < Some(a.id));
            last_real = Some(a.id);
            assert_eq!((req.numerator, req.denominator), (0, 1));
        }
        assert!(p.poll(now).is_none());
    }
    let counts = p.counts();
    assert_eq!(
        counts.planned_real + counts.planned_generated,
        expected as u64
    );
    assert_eq!(due.len() as u64 + counts.dropped, expected as u64);
    assert_eq!(counts.dropped, if busy { 72 } else { 0 });
    assert_eq!(p.pending(), 0);
}

fn jitter(fps: u64) -> Vec<Duration> {
    (0..=10 * fps)
        .map(|i| Duration::from_nanos(i * 1_000_000_000 / fps + (i * 7919 % 10) * 300_000))
        .collect()
}

#[test]
fn jitter_24_to_60() {
    run(jitter(24), 60, (144, 1), 600, false);
}
#[test]
fn jitter_40_to_144() {
    run(jitter(40), 144, (144, 1), 1440, false);
}
#[test]
fn variable_and_busy() {
    let mut times = vec![ms(0)];
    for i in 0..100 {
        let a = 100 * i;
        for offset in [12, 47, 63, 100] {
            times.push(ms(a + offset));
        }
    }
    run(times, 144, (144, 1), 1440, true);
}
#[test]
fn fractional_refresh_and_source() {
    run(jitter(24), 60, (60000, 1001), 600, false);
    let times = (0..=600)
        .map(|i| Duration::from_nanos(i * 1_001_000_000 / 60))
        .collect();
    // Cerrar la última pareja exactamente en el límite de la simulación.
    let mut times: Vec<Duration> = times;
    times[600] = ms(10000);
    run(times, 120, (120, 1), 1200, false);
}

#[test]
fn cut_off_and_invalid_sources() {
    let mut p = planner(60);
    assert!(!p.set_refresh_ratio(60, 0));
    p.push(ms(0), false);
    p.push(ms(40), true);
    p.push(ms(80), false);
    assert_eq!(p.poll(ms(60)).unwrap().kind, Kind::Real);
    assert!(p.poll(ms(90)).is_none());
    let a = Source { id: 3, at: ms(40) };
    let b = Source { id: 4, at: ms(80) };
    let real = p.poll(ms(100)).unwrap();
    assert_eq!(p.request(real, a, None).unwrap().right_id, None);
    let slot = p.poll(ms(117)).unwrap();
    assert!(p.request(slot, b, Some(a)).is_none());
    assert!(p.request(slot, a, None).is_none());
    assert!(p.request(slot, a, Some(Source { id: 3, ..b })).is_none());
    assert_eq!(p.request(slot, a, Some(b)).unwrap().numerator, 16_666_666);
    p.set_enabled(false);
    assert_eq!(p.pending(), 0);
    assert!(p.request(slot, a, Some(b)).is_none());
    p.push(ms(150), false);
    let copy = p.poll(ms(150)).unwrap();
    assert_eq!((copy.kind, copy.due), (Kind::Real, ms(150)));
    p.set_enabled(true);
    p.push(ms(180), false);
    assert_eq!(p.pending(), 0);
}

#[test]
fn final_original_between_ticks_and_cut_limit() {
    let mut p = planner(60);
    p.push(ms(0), false);
    p.push(ms(40), false);
    assert!(p.poll(ms(109)).is_none());
    let end = p.poll(ms(110)).unwrap();
    assert_eq!((end.left, end.right), (ms(40), ms(40)));
    assert!(p.poll(ms(111)).is_none());
    let mut p = planner(30);
    for i in 0..=100 {
        p.push(ms(i * 10), true);
    }
    assert!(p.counts().planned_real <= 30);
    assert_eq!(p.counts().planned_generated, 0);
}

#[test]
fn off_after_idle_poll() {
    let mut p = planner(60);
    assert!(p.poll(ms(99)).is_none());
    p.set_enabled(false);
    assert!(p.push(ms(100), false));
    assert_eq!(p.poll(ms(100)).unwrap().due, ms(100));
}

#[test]
fn fixed_jitter_preserves_originals_and_counts_preemptions() {
    // Same 30 fps source clock with periodic ~3 ms capture jitter, both
    // exact and slightly higher display clocks. A 60 ms delay provides enough
    // lookahead to retract a colliding pending intermediate before sending it.
    for (mode, refresh) in [(Mode::X3, 90), (Mode::X4, 120), (Mode::X3, 120)] {
        let times = jitter(30);
        let mut p = Planner::new(Config {
            mode,
            refresh_hz: refresh,
            min_source_fps: 16,
            delay: ms(60),
            capacity: 16,
        })
        .unwrap();
        let mut next = 0;
        let mut real = std::collections::BTreeSet::new();
        let mut generated = std::collections::BTreeSet::new();
        let mut due = Vec::new();
        for tick in 0..10100 {
            let now = ms(tick);
            while next < times.len() && times[next] <= now {
                assert!(p.push(times[next], false));
                next += 1;
            }
            if let Some(slot) = p.poll(now) {
                assert!(due.last() < Some(&slot.due));
                let gap = Duration::from_nanos(1_000_000_000 / refresh as u64);
                if let Some(last) = due.last() {
                    assert!(slot.due - *last >= gap);
                }
                if due.len() >= refresh as usize {
                    assert!(slot.due - due[due.len() - refresh as usize] >= ms(1000));
                }
                due.push(slot.due);
                if slot.kind == Kind::Real {
                    assert!(real.insert(slot.left));
                } else {
                    assert!(generated.insert((slot.left, slot.right, slot.due)));
                }
                assert!(p.poll(now).is_none());
            }
        }
        let c = p.counts();
        let d = p.drop_counts();
        eprintln!(
            "{mode:?}/{refresh}: sources={} real={} gen={} reject={:?} accepted={:?}",
            times.len(),
            real.len(),
            generated.len(),
            d,
            c
        );
        assert_eq!(real.len(), times.len());
        assert_eq!(d.rejected_real, 0);
        assert_eq!(d.queued_real, 0);
        assert_eq!(
            c.planned_real + c.planned_generated,
            due.len() as u64 + c.dropped
        );
        assert_eq!(d.queued_real + d.queued_generated, c.dropped);
    }
}
