use super::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn id(n: u64) -> SubmissionId {
    SubmissionId {
        generation: 1,
        id: n,
    }
}
fn tracker(capacity: usize) -> RollingMetrics {
    RollingMetrics::new(
        Config {
            window: ms(1000),
            capacity,
        },
        1,
        Duration::ZERO,
    )
    .unwrap()
}

#[test]
fn exact_rates_and_distinct_stages() {
    let mut m = tracker(512);
    for i in 0..60 {
        let t = Duration::from_nanos(i * 1_000_000_000 / 60);
        assert!(m.source(1, t));
        assert!(m.submit(id(i * 2), t, Kind::Real, Some(t)));
        assert!(m.feedback(id(i * 2), Feedback::Presented(t + ms(1))));
        let g = t + ms(2);
        assert!(m.generated(id(i * 2 + 1), g));
        // Synthesis is distinct from accepted submission.
        if i % 2 == 0 {
            assert!(m.submit(id(i * 2 + 1), g, Kind::Generated, Some(t)));
            assert!(m.feedback(id(i * 2 + 1), Feedback::Presented(g + ms(1))));
        } else {
            assert!(m.dropped(1, g, DropStage::Renderer, 1));
        }
    }
    assert!(m.dropped(1, ms(995), DropStage::Capture, 3));
    assert!(m.dropped(1, ms(996), DropStage::Planner, 5));
    assert!(m.backlog(1, ms(998), 2));
    let s = m.snapshot(ms(1000)).unwrap();
    assert_eq!(s.source.per_second, Some(60.));
    assert_eq!(s.generated.per_second, Some(60.));
    assert_eq!(s.real_submitted.per_second, Some(60.));
    assert_eq!(s.generated_submitted.per_second, Some(30.));
    assert_eq!(s.submitted.per_second, Some(90.));
    assert_eq!(s.confirmed.per_second, Some(90.));
    assert!(s.feedback.complete);
    assert_eq!(
        (s.drops.capture, s.drops.planner, s.drops.renderer),
        (3, 5, 30)
    );
    assert_eq!(s.backlog, Some(2));
    assert_eq!(s.source_pacing.gaps.samples, 59);
    assert!((s.source_pacing.one_percent_low_fps.unwrap() - 60.).abs() < 1e-4);
    assert_eq!(s.capture_to_submit.samples.p99, Some(ms(2)));
    assert_eq!(s.capture_to_confirmed.samples.p99, Some(ms(3)));
}

#[test]
fn real_only_latency_is_not_diluted_by_intermediate_samples() {
    let mut m = tracker(512);
    for i in 0..40 {
        let t = ms(i * 20);
        let kind = if i % 2 == 0 { Kind::Real } else { Kind::Generated };
        let latency = if kind == Kind::Real { 50 } else { 5 };
        assert!(m.submit(id(i), t + ms(50), kind, Some(t + ms(50 - latency))));
    }
    let s = m.snapshot(ms(1000)).unwrap();
    assert_eq!(s.real_capture_to_submit.missing, 0);
    assert_eq!(s.real_capture_to_submit.samples.samples, 20);
    assert_eq!(s.real_capture_to_submit.samples.p50, Some(ms(50)));
    assert_eq!(s.capture_to_submit.samples.p50, Some(ms(5)));
    assert_eq!(s.real_capture_to_submit.samples.p95, Some(ms(50)));
}

#[test]
fn measured_feedback_late_partial_and_out_of_order() {
    let mut m = tracker(16);
    assert!(m.submit(id(1), ms(20), Kind::Real, Some(ms(10))));
    assert!(m.submit(id(2), ms(40), Kind::Generated, None));
    assert!(m.submit(id(3), ms(60), Kind::Real, Some(ms(25))));
    assert!(m.submit(id(4), ms(80), Kind::Real, Some(ms(70))));
    let before = m.snapshot(ms(100)).unwrap();
    assert_eq!(before.confirmed.per_second, None);
    assert_eq!(before.feedback.pending, 4);
    // Later submission responds first. No physical presentation inferred from target.
    assert!(m.feedback(id(3), Feedback::Presented(ms(90))));
    assert!(m.feedback(id(1), Feedback::Presented(ms(50))));
    assert!(!m.feedback(id(1), Feedback::Discarded));
    assert!(!m.feedback(id(2), Feedback::Presented(ms(39))));
    assert!(m.feedback(id(2), Feedback::Presented(ms(70))));
    let partial = m.snapshot(ms(100)).unwrap();
    assert_eq!(partial.confirmed.count, 3);
    assert!(!partial.confirmed.complete);
    assert!(!partial.feedback.complete);
    assert_eq!(partial.confirmed_pacing.gaps.p50, None);
    assert_eq!(partial.capture_to_confirmed.missing, 1);
    assert_eq!(partial.capture_to_confirmed.samples.samples, 2);
    assert_eq!(partial.capture_to_confirmed.samples.p99, Some(ms(65)));
    assert!(m.feedback(id(4), Feedback::Discarded));
    let complete = m.snapshot(ms(100)).unwrap();
    assert!(complete.feedback.complete);
    assert_eq!(complete.feedback.discarded, 1);
    assert_eq!(complete.confirmed_pacing.gaps.samples, 2);
    assert_eq!(complete.confirmed_pacing.gaps.p50, Some(ms(20)));
    assert_eq!(complete.confirmed_pacing.one_percent_low_fps, Some(50.));
    assert_eq!(complete.capture_to_submit.missing, 1);
}

#[test]
fn missing_or_lost_feedback_not_a_drop() {
    let mut m = tracker(8);
    assert!(m.submit(id(0), ms(1), Kind::Real, None));
    assert!(m.feedback_lost(id(0)));
    assert!(!m.feedback(id(0), Feedback::Presented(ms(2))));
    let s = m.snapshot(ms(10)).unwrap();
    assert_eq!(s.feedback.lost, 1);
    assert_eq!(s.feedback.discarded, 0);
    assert_eq!(s.confirmed.per_second, None);
    assert_eq!(s.capture_to_submit.samples.p50, None);
    assert_eq!(s.capture_to_confirmed.samples.p50, None);
    assert_eq!(s.capture_to_submit.missing, 1);
}

#[test]
fn bounded_history_marks_incomplete_and_recovers() {
    let mut m = tracker(2);
    for i in 0..3 {
        let t = ms(i * 20);
        assert!(m.source(1, t));
        assert!(m.generated(id(i), t));
        assert!(m.submit(id(i), t, Kind::Generated, Some(t)));
        assert!(m.dropped(1, t, DropStage::Capture, 1));
    }
    let s = m.snapshot(ms(100)).unwrap();
    assert!(!s.source.complete);
    assert!(!s.generated.complete);
    assert!(!s.submitted.complete);
    assert!(!s.drops.complete);
    assert_eq!(s.source.count, 2);
    assert_eq!(s.source.per_second, None);
    assert_eq!(s.capture_to_submit.samples.p50, None);
    assert!(!m.feedback(id(0), Feedback::Discarded));
    let s = m.snapshot(ms(1020)).unwrap();
    assert!(s.source.complete);
    assert_eq!(s.source.count, 2);
    assert_eq!(s.source.per_second, Some(2.));
    assert_eq!(s.source_pacing.gaps.p99, Some(ms(20)));
    assert_eq!(s.drops.capture, 2);
    assert!(s.drops.complete);
    let s = m.snapshot(ms(1200)).unwrap();
    assert_eq!(s.source.per_second, Some(0.));
    assert_eq!(s.source_pacing.gaps.p50, None);
    assert_eq!(s.capture_to_submit.samples.p50, None);
}

#[test]
fn epochs_validation_and_pause() {
    let mut m = tracker(8);
    assert!(m.source(1, ms(10)));
    assert!(!m.source(1, ms(10)));
    assert!(!m.source(1, ms(9)));
    assert!(!m.source(2, ms(20)));
    assert!(m.generated(id(0), ms(15)));
    assert!(!m.generated(id(0), ms(16)));
    assert!(!m.submit(id(0), ms(20), Kind::Real, Some(ms(21))));
    assert!(m.submit(id(0), ms(20), Kind::Real, Some(ms(10))));
    assert!(!m.submit(id(0), ms(20), Kind::Real, None));
    assert!(m.backlog(1, ms(20), 2));
    assert!(m.snapshot(ms(19)).is_none());
    assert!(m.snapshot(ms(100)).is_some());
    assert!(m.snapshot(ms(99)).is_none());
    // A long pause removes backlog, rates naturally decay to zero.
    let paused = m.snapshot(ms(2000)).unwrap();
    assert_eq!(paused.backlog, None);
    assert_eq!(paused.submitted.per_second, Some(0.));
    assert!(!m.source(1, ms(500)));
    assert!(!m.reset(1, Duration::ZERO));
    assert!(m.reset(2, Duration::ZERO));
    assert!(!m.feedback(id(0), Feedback::Discarded));
    assert!(m.source(2, Duration::ZERO));
    let s = m.snapshot(Duration::ZERO).unwrap();
    assert_eq!(s.source.per_second, None);
    assert_eq!(s.submitted.count, 0);
}

#[test]
fn percentile_and_low_use_slowest_tail() {
    let mut scratch = Vec::with_capacity(150);
    let mut t = Duration::ZERO;
    let times = std::iter::once(t).chain((0..100).map(|i| {
        t += if i == 99 { ms(100) } else { ms(10) };
        t
    }));
    let p = pacing(times, true, &mut scratch);
    assert_eq!(p.gaps.samples, 100);
    assert_eq!(p.gaps.p50, Some(ms(10)));
    assert_eq!(p.gaps.p95, Some(ms(10)));
    assert_eq!(p.gaps.p99, Some(ms(10)));
    assert_eq!(p.one_percent_low_fps, Some(10.));
}

#[test]
fn measured_gpu_cost_ages_out() {
    let mut m = tracker(8);
    assert_eq!(m.snapshot(ms(1)).unwrap().gpu_time.p95, None);
    assert!(m.gpu_time(1, ms(15), ms(3)));
    assert!(m.gpu_time(1, ms(20), ms(5)));
    assert!(!m.gpu_time(2, ms(21), ms(1)));
    assert!(!m.gpu_time(1, ms(19), ms(1)));
    let s = m.snapshot(ms(100)).unwrap();
    assert_eq!(s.gpu_time.samples, 2);
    assert_eq!(s.gpu_time.p95, Some(ms(5)));
    assert_eq!(m.snapshot(ms(1500)).unwrap().gpu_time.p95, None);
}
