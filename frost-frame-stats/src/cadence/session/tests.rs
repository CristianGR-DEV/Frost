use super::*;
use crate::cadence::Mode;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn output() -> Output {
    Output {
        size: (1280, 720),
        config: Config {
            mode: Mode::X2,
            refresh_hz: 100,
            min_source_fps: 20,
            delay: ms(20),
            capacity: 4,
        },
        refresh: None,
        enabled: true,
    }
}
fn session() -> Session<u64> {
    let mut s = Session::new(Limits {
        jobs: 2,
        feedback: 2,
        source_bytes: 40,
        max_lateness: ms(30),
    })
    .unwrap();
    assert_eq!(s.start(output()), Some(1));
    s
}
fn add(s: &mut Session<u64>, at: u64) {
    s.source(s.epoch().unwrap(), Source { id: at, at: ms(at) }, at, 10)
        .unwrap();
}
fn pair(s: &mut Session<u64>) -> Job<u64> {
    add(s, 0);
    add(s, 20);
    s.poll(ms(20), true).unwrap()
}

#[test]
fn reverse_completion_and_feedback() {
    let mut s = session();
    let a = pair(&mut s);
    let b = s.poll(ms(30), true).unwrap();
    assert_eq!(a.sources(), (&0, None));
    assert_eq!(b.sources(), (&0, Some(&20)));
    assert_eq!(b.request().left_id, 0);
    assert_eq!(b.request().right_id, Some(20));
    let key = s.submit(b, ms(31), |_, _| true).unwrap();
    assert!(a.cancelled());
    assert!(s.submit(a, ms(32), |_, _| panic!()).is_none());
    assert_eq!(s.totals().presented, 0);
    assert!(!s.feedback(key, Feedback::Presented(ms(30))));
    assert!(s.feedback(key, Feedback::Presented(ms(35))));
    assert!(!s.feedback(key, Feedback::Discarded));
    let t = s.totals();
    assert_eq!(
        (t.sent_real, t.sent_generated, t.presented, t.render_dropped),
        (0, 1, 1, 1)
    );
}

#[test]
fn stop_start_resize_and_close() {
    let mut s = session();
    let old = pair(&mut s);
    s.stop();
    assert!(old.cancelled());
    assert_eq!(s.bytes(), 10);
    assert_eq!(s.start(output()), Some(2));
    let current = pair(&mut s);
    assert!(s.submit(old, ms(999), |_, _| panic!()).is_none());
    let key = s.submit(current, ms(21), |_, _| true).unwrap();
    let generated = s.poll(ms(30), true).unwrap();
    let mut out = output();
    out.size = (1920, 1080);
    out.refresh = Some((60000, 1001));
    assert_eq!(s.start(out), Some(3));
    assert!(generated.cancelled());
    assert!(!s.feedback(key, Feedback::Presented(ms(40))));
    assert!(s.submit(generated, ms(40), |_, _| panic!()).is_none());
    assert_eq!(s.totals().feedback_lost, 1);
    assert_eq!(s.bytes(), 0);
    let job = pair(&mut s);
    out.config.mode = Mode::Adaptive { target_fps: 50 };
    assert_eq!(s.start(out), Some(4));
    assert!(job.cancelled());
    drop(job);
    let live = pair(&mut s);
    s.close();
    assert!(live.cancelled());
    assert!(s.start(output()).is_none());
    assert!(s.submit(live, ms(25), |_, _| panic!()).is_none());
    assert_eq!((s.in_flight(), s.pending(), s.bytes()), (0, 0, 0));
    assert_eq!(s.totals().render_dropped, 4);
}

#[test]
fn cut_across_worker_and_memory_limit() {
    let mut s = session();
    let a = pair(&mut s);
    let b = s.poll(ms(30), true).unwrap();
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let worker = scope.spawn(move || {
            rx.recv().unwrap();
            assert!(a.cancelled() && b.cancelled());
            (a, b)
        });
        assert_eq!(s.cut(), Some(2));
        add(&mut s, 0);
        add(&mut s, 20);
        assert!(s.poll(ms(20), true).is_none());
        assert_eq!(s.in_flight(), 2);
        assert_eq!(s.bytes(), 40);
        let src = Source { id: 40, at: ms(40) };
        assert_eq!(s.source(2, src, 40, 10), Err(40));
        tx.send(()).unwrap();
        let (a, b) = worker.join().unwrap();
        drop(a);
        drop(b);
        assert_eq!(s.in_flight(), 0);
        assert_eq!(s.bytes(), 20);
        assert_eq!(s.source(2, src, 40, 10), Ok(()));
        assert!(s.source(2, src, 40, 10).is_err());
    });
    s.close();
    assert_eq!(s.bytes(), 0);
    assert_eq!(s.totals().rejected_memory, 1);
    assert_eq!(s.totals().render_dropped, 2);
}

#[test]
fn busy_500ms_and_late_result() {
    let mut s = session();
    let delayed = pair(&mut s);
    for now in (30..=520).step_by(10) {
        if now % 20 == 0 {
            add(&mut s, now);
        }
        assert!(s.poll(ms(now), false).is_none());
        assert!(s.pending() <= 4 && s.bytes() <= 40);
    }
    assert!(delayed.cancelled());
    assert!(s.submit(delayed, ms(520), |_, _| panic!()).is_none());
    assert_eq!(s.totals().plan.dropped, 50);
    let next = s.poll(ms(530), true).unwrap();
    assert_eq!(next.request().target, ms(530));
    assert!(s.submit(next, ms(531), |_, _| false).is_none());
    assert_eq!(s.totals().render_dropped, 2);
    assert_eq!(s.totals().pending_feedback, 0);
    s.stop();
    assert_eq!(s.bytes(), 0);
}

#[test]
fn feedback_capacity_and_foreign_session() {
    let mut s = session();
    let mut other = session();
    let foreign = pair(&mut other);
    let real = pair(&mut s);
    assert!(s.submit(foreign, ms(20), |_, _| panic!()).is_none());
    assert_eq!(other.in_flight(), 0);
    let first = s.submit(real, ms(20), |_, _| true).unwrap();
    let mid = s.poll(ms(30), true).unwrap();
    let second = s.submit(mid, ms(30), |_, _| true).unwrap();
    add(&mut s, 40);
    let last = s.poll(ms(40), true).unwrap();
    let third = s.submit(last, ms(40), |_, _| true).unwrap();
    assert!(!s.feedback(first, Feedback::Discarded));
    assert!(s.feedback(third, Feedback::Discarded));
    assert!(s.feedback(second, Feedback::Presented(ms(41))));
    let t = s.totals();
    assert_eq!(
        (
            t.sent_real,
            t.sent_generated,
            t.presented,
            t.discarded,
            t.feedback_lost,
            t.pending_feedback
        ),
        (2, 1, 1, 1, 1, 0)
    );
}

#[test]
fn resource_outlives_owner_exactly_once() {
    struct Resource(Arc<AtomicUsize>);
    impl Drop for Resource {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let destroyed = Arc::new(AtomicUsize::new(0));
    let mut s = Session::new(Limits {
        jobs: 1,
        feedback: 1,
        source_bytes: 10,
        max_lateness: ms(20),
    })
    .unwrap();
    let epoch = s
        .start(Output {
            enabled: false,
            ..output()
        })
        .unwrap();
    let used = s.used.clone();
    assert!(s
        .source(
            epoch,
            Source { id: 1, at: ms(0) },
            Resource(destroyed.clone()),
            10
        )
        .is_ok());
    let job = s.poll(ms(0), true).unwrap();
    drop(s);
    assert!(job.cancelled());
    assert_eq!(destroyed.load(Ordering::SeqCst), 0);
    assert_eq!(used.load(Ordering::Acquire), 10);
    drop(job);
    assert_eq!(destroyed.load(Ordering::SeqCst), 1);
    assert_eq!(used.load(Ordering::Acquire), 0);
}

#[test]
fn delayed_capture_does_not_rewind_clock() {
    let mut s = session();
    add(&mut s, 0);
    assert!(s.poll(ms(19), true).is_none());
    add(&mut s, 18);
    assert!(s.poll(ms(18), true).is_none());
    assert_eq!(s.clock, Some(ms(19)));
    assert!(s.poll(ms(20), true).is_some());
    assert_eq!(s.in_flight(), 0);
    assert_eq!(s.totals().render_dropped, 1);
}
