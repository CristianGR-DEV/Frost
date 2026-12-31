use super::*;
use crate::{
    rolling::{Config as RollingConfig, DropStage, RollingMetrics},
    Feedback, Kind, SubmissionId,
};
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn id(n: u64) -> SubmissionId {
    SubmissionId {
        generation: 1,
        id: n,
    }
}
fn history(capacity: usize) -> History {
    History::new(
        Config {
            period: ms(500),
            capacity,
        },
        1,
        Duration::ZERO,
    )
    .unwrap()
}
fn hardware(cpu: f64) -> Input {
    Input {
        rolling: None,
        hardware: HardwareSample {
            cpu_busy_percent: Some(cpu),
            ..HardwareSample::default()
        },
    }
}

#[test]
fn actual_rolling_rates_and_confirmed_not_planned_or_inferred() {
    let mut m = RollingMetrics::new(
        RollingConfig {
            window: ms(1000),
            capacity: 256,
        },
        1,
        Duration::ZERO,
    )
    .unwrap();
    for i in 0..30 {
        let t = Duration::from_nanos(i * 1_000_000_000 / 30);
        assert!(m.source(1, t));
        assert!(m.submit(id(i * 2), t + ms(1), Kind::Real, Some(t)));
        assert!(m.generated(id(i * 2 + 1), t + ms(5)));
        if i % 2 == 0 {
            assert!(m.submit(id(i * 2 + 1), t + ms(6), Kind::Generated, Some(t)));
        } else {
            assert!(m.dropped(1, t + ms(6), DropStage::Renderer, 1));
        }
        assert!(m.gpu_time(1, t + ms(6), ms(3)));
    }
    let mut h = history(4);
    let s = m.snapshot(ms(1000)).unwrap();
    assert!(h.push(
        1,
        ms(1000),
        Input {
            rolling: Some(s),
            hardware: HardwareSample {
                gpu_busy_percent: Some(95.),
                cpu_busy_percent: Some(50.),
                gpu_temperature_millic: Some(52_100),
                ram_used_bytes: Some(2 << 30),
                process_cpu_percent_one_core: Some(220.),
                ..HardwareSample::default()
            }
        }
    ));
    let latest = |metric| h.latest(metric).unwrap().value;
    assert_eq!(latest(Metric::SourceFps), Some(30.));
    assert_eq!(latest(Metric::GeneratedCopiedFps), Some(15.)); // 30 synth completed, 15 actually copied
    assert_eq!(latest(Metric::TotalCopiedFps), Some(45.));
    assert_eq!(latest(Metric::ConfirmedFps), None);
    assert_eq!(latest(Metric::RendererDrops), Some(15.));
    assert_eq!(latest(Metric::CaptureToCopyP95Ms), Some(6.));
    assert_eq!(latest(Metric::GpuTimeP95Ms), Some(3.));
    assert_eq!(latest(Metric::GpuTemperature), Some(52.1));
    assert_eq!(latest(Metric::RamUsedGiB), Some(2.));
    assert!(h.latest(Metric::CopiedFrameP95Ms).unwrap().value.is_some());
    // Only one feedback leaves physical series unavailable, even though
    // rolling's confirmed lower bound is non-zero. Complete feedback populates it.
    assert!(m.feedback(id(0), Feedback::Presented(ms(8))));
    let partial = m.snapshot(ms(1000)).unwrap();
    assert_eq!(partial.confirmed.per_second, Some(1.));
    assert!(h.push(
        1,
        ms(1001),
        Input {
            rolling: Some(partial),
            hardware: HardwareSample::default()
        }
    ));
    assert_eq!(h.latest(Metric::ConfirmedFps).unwrap().value, None);
    for i in 0..30 {
        let t = Duration::from_nanos(i * 1_000_000_000 / 30);
        if i != 0 {
            assert!(m.feedback(id(i * 2), Feedback::Presented(t + ms(8))));
        }
        if i % 2 == 0 {
            assert!(m.feedback(id(i * 2 + 1), Feedback::Presented(t + ms(12))));
        }
    }
    let complete = m.snapshot(ms(1000)).unwrap();
    assert!(complete.feedback.complete);
    assert!(h.push(
        1,
        ms(1002),
        Input {
            rolling: Some(complete),
            hardware: HardwareSample::default()
        }
    ));
    assert_eq!(h.latest(Metric::ConfirmedFps).unwrap().value, Some(45.));
}

#[test]
fn jittered_reporting_replaces_bucket_and_preserves_explicit_gaps() {
    let mut h = history(8);
    assert!(h.push(1, ms(100), hardware(30.)));
    assert!(h.push(1, ms(520), hardware(32.)));
    assert!(h.push(1, ms(1600), hardware(31.)));
    let points = h.series(Metric::CpuLoad).collect::<Vec<_>>();
    assert_eq!(
        points.iter().map(|p| p.at).collect::<Vec<_>>(),
        [ms(0), ms(500), ms(1000), ms(1500)]
    );
    assert_eq!(
        points.iter().map(|p| p.value).collect::<Vec<_>>(),
        [Some(30.), Some(32.), None, Some(31.)]
    );
    assert_eq!(points[2].sampled_at, None);
    assert_eq!(points[3].sampled_at, Some(ms(1600)));
    assert!(h.advance(1, ms(2000)));
    assert_eq!(h.latest(Metric::CpuLoad).unwrap().value, None);
    assert!(h.push(1, ms(2000), hardware(33.)));
    assert!(!h.push(1, ms(2000), hardware(99.)));
    assert!(h.advance(1, ms(2200)));
    assert_eq!(h.latest(Metric::CpuLoad).unwrap().value, Some(33.));
    assert!(h.push(1, ms(2300), hardware(34.)));
    assert_eq!(h.len(), 5);
    assert_eq!(
        h.latest(Metric::CpuLoad).unwrap(),
        GraphPoint {
            at: ms(2000),
            sampled_at: Some(ms(2300)),
            value: Some(34.)
        }
    );
}

#[test]
fn epoch_resize_and_clock_reversal_clear_histories_not_memory() {
    let mut h = history(4);
    assert!(h.push(1, ms(1000), hardware(60.)));
    let allocated = h.rows.capacity();
    assert!(!h.push(1, ms(999), hardware(12.)));
    assert!(!h.advance(1, ms(999)));
    assert!(!h.push(2, ms(1200), hardware(40.)));
    assert!(!h.reset(1, Duration::ZERO));
    assert!(h.reset(2, Duration::ZERO));
    assert_eq!(h.rows.capacity(), allocated);
    assert!(h.is_empty());
    assert_eq!(h.epoch(), 2);
    assert!(!h.push(1, ms(1500), hardware(42.)));
    assert!(h.push(2, ms(100), hardware(20.)));
    assert_eq!(h.series(Metric::CpuLoad).len(), 1);
    assert_eq!(h.latest(Metric::CpuLoad).unwrap().value, Some(20.));
}

#[test]
fn bounded_history_large_time_jump_and_capacity_reuse() {
    let config = Config::for_window(Duration::from_secs(60), ms(500)).unwrap();
    assert_eq!(config.capacity, 121);
    let mut h = history(4);
    let allocated = h.rows.capacity();
    for i in 0..100 {
        assert!(h.push(1, ms(i * 500), hardware((i % 100) as f64)));
    }
    assert_eq!(h.len(), 4);
    assert_eq!(h.rows.capacity(), allocated);
    assert_eq!(h.series(Metric::CpuLoad).next().unwrap().at, ms(96 * 500));
    // Huge missed-report gap is capped, no unbounded per-tick loop or growth.
    let huge = Duration::from_secs(1_000_000_000);
    assert!(h.advance(1, huge));
    assert_eq!(h.rows.capacity(), allocated);
    assert_eq!(h.len(), 4);
    assert!(h
        .series(Metric::CpuLoad)
        .all(|p| p.value.is_none() && p.sampled_at.is_none()));
    assert_eq!(h.latest(Metric::CpuLoad).unwrap().at, huge);
    assert!(h.push(1, huge, hardware(50.)));
    assert_eq!(h.latest(Metric::CpuLoad).unwrap().value, Some(50.));
    assert!(Config::for_window(Duration::MAX, Duration::from_nanos(1)).is_none());
    assert!(Config::for_window(ms(500), Duration::ZERO).is_none());
}

#[test]
fn missing_hardware_not_zero_and_scales_follow_units() {
    let mut h = history(3);
    assert!(h.push(
        1,
        ms(1),
        Input {
            rolling: None,
            hardware: HardwareSample {
                cpu_busy_percent: Some(0.),
                gpu_busy_percent: Some(f64::NAN),
                gpu_temperature_millic: Some(-5000),
                cpu_temperature_millic: Some(999999),
                process_cpu_percent_one_core: Some(210.),
                vram_used_bytes: None,
                ..HardwareSample::default()
            }
        }
    ));
    assert_eq!(h.latest(Metric::CpuLoad).unwrap().value, Some(0.));
    assert_eq!(h.latest(Metric::GpuLoad).unwrap().value, None);
    assert_eq!(h.latest(Metric::CpuTemperature).unwrap().value, None);
    assert_eq!(h.latest(Metric::GpuTemperature).unwrap().value, Some(-5.));
    assert_eq!(h.scale(Metric::CpuLoad), Some(Scale { min: 0., max: 100. }));
    assert_eq!(h.scale(Metric::GpuLoad), None);
    let s = h.scale(Metric::ProcessCpuOneCore).unwrap();
    assert!(s.max >= 210.);
    assert_eq!(s.normalize(None), None);
    assert!(h.scale(Metric::GpuTemperature).unwrap().min <= -5.);
    assert_eq!(
        Metric::VramUsedGiB.format(h.latest(Metric::VramUsedGiB).unwrap().value),
        "N/D"
    );
    assert_eq!(Metric::ConfirmedFps.format(None), "N/D");
    assert_eq!(Metric::CpuLoad.format(Some(0.)), "0.0%");
}

#[test]
fn truncated_rolling_and_partial_latency_are_gaps() {
    let mut m = RollingMetrics::new(
        RollingConfig {
            window: ms(1000),
            capacity: 2,
        },
        1,
        Duration::ZERO,
    )
    .unwrap();
    for i in 0..3 {
        let t = ms(i * 10);
        assert!(m.source(1, t));
        assert!(m.submit(id(i), t, Kind::Real, None));
        assert!(m.dropped(1, t, DropStage::Planner, 1));
    }
    let mut h = history(4);
    assert!(h.push(
        1,
        ms(1000),
        Input {
            rolling: m.snapshot(ms(1000)),
            hardware: HardwareSample::default()
        }
    ));
    assert_eq!(h.latest(Metric::SourceFps).unwrap().value, None);
    assert_eq!(h.latest(Metric::TotalCopiedFps).unwrap().value, None);
    assert_eq!(h.latest(Metric::PlannerDrops).unwrap().value, None);
    assert_eq!(h.latest(Metric::CaptureToCopyP95Ms).unwrap().value, None);
}

#[test]
fn x11_proxy_preserves_copy_timing_and_gaps_without_claiming_game_or_panel_fps() {
    let mut m = RollingMetrics::new(
        RollingConfig {
            window: ms(1000),
            capacity: 8,
        },
        1,
        ms(0),
    )
    .unwrap();
    for i in 0..3 {
        let t = ms(20 * i);
        assert!(m.source(1, t));
        assert!(m.submit(id(i), t + ms(3), Kind::Real, Some(t)));
        // Even accidentally forwarded copy acknowledgements cannot establish display.
        assert!(m.feedback(id(i), Feedback::Presented(t + ms(4))));
    }
    let mut h = history(6);
    let input = Input {
        rolling: m.snapshot(ms(1000)),
        ..Input::default()
    };
    assert!(h.push_x11_capture(1, ms(1000), input));
    assert!(!h.push_x11_capture(1, ms(999), input));
    let value = |metric| h.latest(metric).unwrap().value;
    assert_eq!(value(Metric::CaptureProxyFps), Some(3.));
    assert_eq!(value(Metric::CaptureProxyP95Ms), Some(20.));
    assert_eq!(value(Metric::TotalCopiedFps), Some(3.));
    assert_eq!(value(Metric::CaptureToCopyP95Ms), Some(3.));
    for metric in [
        Metric::SourceFps,
        Metric::SourceFrameP95Ms,
        Metric::ConfirmedFps,
    ] {
        assert_eq!(value(metric), None);
    }
    assert!(h.advance(1, ms(2000)));
    for metric in [Metric::CaptureProxyFps, Metric::TotalCopiedFps] {
        assert!(h
            .series(metric)
            .rev()
            .take(2)
            .all(|p| p.sampled_at.is_none() && p.value.is_none()));
    }
}
