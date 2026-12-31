//! Bounded async spatial transport. The capture owner never waits for a GPU.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Instant,
};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effective<K> {
    Gpu(K),
    Cpu,
}
pub trait Backend<K> {
    fn render(&mut self, src: &[u8], dst: &mut [u8]) -> Result<Effective<K>, String>;
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stamp {
    pub epoch: u64,
    pub sequence: u64,
    pub captured: Instant,
    /// A repeated read may verify identical pixels without counting a new source.
    pub verified: Instant,
    pub deadline: Instant,
}
/// Cold-start estimate for CPU conversion/upload/check (not GPU time or
/// guaranteed bandwidth), then conservative observed worst tail + margin.
/// A fresh check after blocking X operations is still mandatory.
pub fn copy_tail(
    upload_bytes: usize,
    observed: Option<std::time::Duration>,
) -> std::time::Duration {
    use std::time::Duration;
    let byte_ms = (upload_bytes as u64).saturating_add(1024 * 1024 - 1) / (1024 * 1024);
    let cold = Duration::from_millis(byte_ms.saturating_add(3));
    let measured = observed.map_or(Duration::ZERO, |d| {
        d.saturating_add(d / 4)
            .saturating_add(Duration::from_millis(1))
    });
    cold.max(measured)
}
pub fn can_copy(
    stamp: Stamp,
    epoch: u64,
    latest_sequence: u64,
    now: Instant,
    tail: std::time::Duration,
) -> bool {
    stamp.epoch == epoch
        && stamp.sequence == latest_sequence
        && now
            .checked_add(tail)
            .is_some_and(|end| end < stamp.deadline)
}
#[derive(Clone)]
pub struct Gate(Arc<AtomicBool>);
impl Default for Gate {
    fn default() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}
struct Lease(Arc<AtomicBool>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release)
    }
}
impl Gate {
    pub fn busy(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn acquire(&self) -> Option<Lease> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Lease(self.0.clone()))
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Spec<K> {
    pub input: (u32, u32),
    pub output: (u32, u32),
    pub expected: K,
    pub allow_cpu: bool,
    pub staging_limit: usize,
}
impl<K> Spec<K> {
    fn sizes(&self) -> Result<(usize, usize), String> {
        let len = |(w, h): (u32, u32)| -> Option<usize> {
            if w == 0 || h == 0 {
                return None;
            }
            (w as usize).checked_mul(h as usize)?.checked_mul(3)
        };
        let a = len(self.input).ok_or("invalid source geometry")?;
        let b = len(self.output).ok_or("invalid output geometry")?;
        // No resolution policy here: backend Config/device checks and the
        // owner's measured transport allowance decide admission.
        if a.checked_add(b)
            .filter(|n| *n <= self.staging_limit)
            .is_none()
        {
            return Err("GPU spatial pilot: staging budget exceeded".into());
        }
        Ok((a, b))
    }
}
struct Job {
    stamp: Stamp,
    source: Vec<u8>,
    out: Vec<u8>,
}
pub struct Output<K> {
    pub stamp: Stamp,
    pub pixels: Vec<u8>,
    source: Vec<u8>,
    pub effective: Effective<K>,
}
enum Event<K> {
    Ready(Vec<u8>, Vec<u8>),
    Done(Output<K>),
    Failed(String),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Offer {
    WaitForInit,
    AlreadyHandled,
    Submit,
    Retire,
}
pub enum Poll<K> {
    Initializing,
    Idle,
    Pending,
    ExpiredPending,
    Output(Output<K>),
    Discarded,
    Failed(String),
}
pub struct Worker<K> {
    tx: mpsc::SyncSender<Job>,
    rx: mpsc::Receiver<Event<K>>,
    cancel: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    spec: Spec<K>,
    sizes: (usize, usize),
    buffer: Option<(Vec<u8>, Vec<u8>)>,
    flight: Option<Stamp>,
    last: Option<u64>,
    initialized: bool,
    failed: bool,
}
impl<K: Copy + Eq + Send + 'static> Worker<K> {
    pub fn start<B: Backend<K> + 'static, F: FnOnce() -> Result<B, String> + Send + 'static>(
        gate: &Gate,
        spec: Spec<K>,
        factory: F,
    ) -> Result<Self, String> {
        let sizes = spec.sizes()?;
        let lease = gate
            .acquire()
            .ok_or("previous spatial worker still owns GPU")?;
        let (tx, jobs) = mpsc::sync_channel::<Job>(1);
        let (events, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        let handle = thread::Builder::new()
            .name("frost-spatial".into())
            .spawn(move || {
                let _lease = lease; // held until backend destructor has completed
                let fail = |e: String| {
                    let _ = events.try_send(Event::Failed(e));
                };
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let mut backend = match factory() {
                    Ok(b) => b,
                    Err(e) => {
                        fail(e);
                        return;
                    }
                };
                let mut out = Vec::new();
                let mut source = Vec::new();
                if out.try_reserve_exact(sizes.1).is_err()
                    || source.try_reserve_exact(sizes.0).is_err()
                {
                    fail("spatial staging allocation failed".into());
                    return;
                }
                out.resize(sizes.1, 0);
                source.resize(sizes.0, 0);
                if cancelled.load(Ordering::Acquire)
                    || events.try_send(Event::Ready(source, out)).is_err()
                {
                    return;
                }
                while let Ok(mut j) = jobs.recv() {
                    if cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    if Instant::now() >= j.stamp.deadline {
                        fail("spatial job expired before dispatch".into());
                        return;
                    }
                    let effective = match backend.render(&j.source, &mut j.out) {
                        Ok(e) => e,
                        Err(e) => {
                            fail(e);
                            return;
                        }
                    };
                    if effective != Effective::Gpu(spec.expected)
                        && !(spec.allow_cpu && effective == Effective::Cpu)
                    {
                        fail("unexpected spatial backend identity".into());
                        return;
                    }
                    if cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    if events
                        .try_send(Event::Done(Output {
                            stamp: j.stamp,
                            pixels: j.out,
                            source: j.source,
                            effective,
                        }))
                        .is_err()
                    {
                        return;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            rx,
            cancel,
            handle: Some(handle),
            spec,
            sizes,
            buffer: None,
            flight: None,
            last: None,
            initialized: false,
            failed: false,
        })
    }
    pub fn ready(&self) -> bool {
        self.initialized && !self.failed && self.flight.is_none() && self.buffer.is_some()
    }
    /// During initialization no Frost overlay is visible: keep latest source.
    /// Once running, never queue a newer original behind a busy render.
    pub fn offer(&self, sequence: u64) -> Offer {
        if self.failed {
            Offer::Retire
        } else if !self.initialized {
            Offer::WaitForInit
        } else if self.last.is_some_and(|last| sequence <= last) {
            Offer::AlreadyHandled
        } else if self.ready() {
            Offer::Submit
        } else {
            Offer::Retire
        }
    }
    pub fn pending(&self) -> bool {
        self.flight.is_some()
    }
    pub fn submit(&mut self, stamp: Stamp, source: &[u8], now: Instant) -> bool {
        if !self.ready()
            || source.len() != self.sizes.0
            || stamp.captured > stamp.verified
            || stamp.verified > now
            || stamp.deadline <= now
            || self.last.is_some_and(|s| stamp.sequence <= s)
        {
            return false;
        }
        let (mut staging, out) = self.buffer.take().unwrap();
        staging.copy_from_slice(source);
        // Copying a large staging buffer can consume the remaining deadline.
        if Instant::now() >= stamp.deadline {
            self.buffer = Some((staging, out));
            return false;
        }
        let job = Job {
            stamp,
            source: staging,
            out,
        };
        match self.tx.try_send(job) {
            Ok(()) => {
                self.flight = Some(stamp);
                self.last = Some(stamp.sequence);
                true
            }
            Err(e) => {
                let j = match e {
                    mpsc::TrySendError::Full(j) | mpsc::TrySendError::Disconnected(j) => j,
                };
                self.buffer = Some((j.source, j.out));
                false
            }
        }
    }
    pub fn poll(&mut self, epoch: u64, now: Instant) -> Poll<K> {
        if self.failed {
            return Poll::Failed("spatial worker retired".into());
        }
        match self.rx.try_recv() {
            Ok(Event::Ready(src, v)) => {
                self.initialized = true;
                self.buffer = Some((src, v));
                Poll::Idle
            }
            Ok(Event::Done(v)) => {
                let matching = self.flight.take() == Some(v.stamp);
                if !matching || v.stamp.epoch != epoch || v.stamp.deadline <= now {
                    self.buffer = Some((v.source, v.pixels));
                    Poll::Discarded
                } else {
                    Poll::Output(v)
                }
            }
            Ok(Event::Failed(e)) => {
                self.failed = true;
                self.flight = None;
                Poll::Failed(e)
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.failed = true;
                self.flight = None;
                Poll::Failed("spatial worker disconnected".into())
            }
            Err(mpsc::TryRecvError::Empty) => match self.flight {
                Some(s) if s.epoch != epoch || s.deadline <= now => Poll::ExpiredPending,
                Some(_) => Poll::Pending,
                None if !self.initialized => Poll::Initializing,
                None => Poll::Idle,
            },
        }
    }
    /// Call after the owner has copied pixels. No second job while output leased.
    pub fn recycle(&mut self, output: Output<K>) -> bool {
        if self.buffer.is_some()
            || self.flight.is_some()
            || Some(output.stamp.sequence) != self.last
            || output.pixels.len() != self.sizes.1
        {
            return false;
        }
        self.buffer = Some((output.source, output.pixels));
        true
    }
    pub fn requested(&self) -> K {
        self.spec.expected
    }
}
impl<K> Drop for Worker<K> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if self.handle.as_ref().is_some_and(|h| h.is_finished()) {
            let _ = self.handle.take().unwrap().join();
        } /* otherwise detach; channel sender closes after drop */
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    struct Fake(Effective<u8>);
    impl Backend<u8> for Fake {
        fn render(&mut self, src: &[u8], dst: &mut [u8]) -> Result<Effective<u8>, String> {
            dst.fill(src[0]);
            Ok(self.0)
        }
    }
    fn spec() -> Spec<u8> {
        Spec {
            input: (1, 1),
            output: (2, 2),
            expected: 7,
            allow_cpu: false,
            staging_limit: 15,
        }
    }
    fn await_poll(w: &mut Worker<u8>, epoch: u64) -> Poll<u8> {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            let p = w.poll(epoch, Instant::now());
            if !matches!(p, Poll::Initializing | Poll::Pending) {
                return p;
            }
            assert!(Instant::now() < end);
            thread::yield_now()
        }
    }
    fn stamp(seq: u64) -> Stamp {
        let captured = Instant::now();
        Stamp {
            epoch: 1,
            sequence: seq,
            captured,
            verified: captured,
            deadline: captured + Duration::from_secs(4),
        }
    }
    #[test]
    fn copy_admission_rejects_newer_sources_and_tail_overrun() {
        let s = stamp(7);
        assert!(can_copy(s, 1, 7, s.verified, Duration::from_millis(10)));
        assert!(!can_copy(s, 1, 8, s.verified, Duration::ZERO));
        assert!(!can_copy(s, 2, 7, s.verified, Duration::ZERO));
        assert!(!can_copy(
            s,
            1,
            7,
            s.deadline - Duration::from_millis(5),
            Duration::from_millis(5)
        ));
        assert!(!can_copy(s, 1, 7, s.deadline, Duration::ZERO));
        let cold = copy_tail(1920 * 1080 * 4, None);
        assert!(cold >= Duration::from_millis(10));
        assert!(
            copy_tail(1920 * 1080 * 4, Some(Duration::from_millis(30)))
                >= Duration::from_millis(38)
        );
    }
    #[test]
    fn submission_rechecks_actual_clock_after_staging() {
        let g = Gate::default();
        let mut w = Worker::start(&g, spec(), || Ok(Fake(Effective::Gpu(7)))).unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        let now = Instant::now();
        let captured = now - Duration::from_millis(10);
        let s = Stamp {
            epoch: 1,
            sequence: 1,
            captured,
            verified: captured,
            deadline: now - Duration::from_millis(1),
        };
        assert!(!w.submit(s, &[1, 2, 3], captured));
        assert!(w.ready());
        assert!(!w.pending());
    }
    #[test]
    fn one_inflight_recycle() {
        let g = Gate::default();
        let mut w = Worker::start(&g, spec(), || Ok(Fake(Effective::Gpu(7)))).unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        assert!(w.submit(stamp(1), &[9, 0, 0], Instant::now()));
        assert!(!w.submit(stamp(2), &[8, 0, 0], Instant::now()));
        let Poll::Output(out) = await_poll(&mut w, 1) else {
            panic!()
        };
        assert_eq!(out.pixels, vec![9; 12]);
        assert!(!w.ready());
        assert!(w.recycle(out));
        assert!(w.ready());
        assert!(!w.submit(stamp(1), &[9, 0, 0], Instant::now()));
    }
    #[test]
    fn wrong_epoch_discards() {
        let g = Gate::default();
        let mut w = Worker::start(&g, spec(), || Ok(Fake(Effective::Gpu(7)))).unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        assert!(w.submit(stamp(1), &[9, 0, 0], Instant::now()));
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            if matches!(w.poll(2, Instant::now()), Poll::Discarded) {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now()
        }
        assert!(w.ready());
    }
    #[test]
    fn rejects_wrong_gpu_and_unauthorized_cpu() {
        for e in [Effective::Gpu(8), Effective::Cpu] {
            let g = Gate::default();
            let mut w = Worker::start(&g, spec(), move || Ok(Fake(e))).unwrap();
            assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
            assert!(w.submit(stamp(1), &[9, 0, 0], Instant::now()));
            assert!(matches!(await_poll(&mut w, 1), Poll::Failed(_)));
        }
    }
    #[test]
    fn cpu_explicit() {
        let g = Gate::default();
        let mut s = spec();
        s.allow_cpu = true;
        let mut w = Worker::start(&g, s, || Ok(Fake(Effective::Cpu))).unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        assert!(w.submit(stamp(1), &[9, 0, 0], Instant::now()));
        let Poll::Output(o) = await_poll(&mut w, 1) else {
            panic!()
        };
        assert_eq!(o.effective, Effective::Cpu)
    }
    #[test]
    fn bound_and_geometry() {
        let g = Gate::default();
        let mut s = spec();
        s.staging_limit = 14;
        assert!(Worker::start(&g, s, || Ok(Fake(Effective::Gpu(7)))).is_err());
        s.input = (1280, 720);
        s.output = (1920, 1080);
        s.staging_limit = 3 * (1280 * 720 + 1920 * 1080);
        assert_eq!(s.sizes().unwrap(), (1280 * 720 * 3, 1920 * 1080 * 3));
        s.staging_limit -= 1;
        assert!(s.sizes().is_err());
        s.input = (0, 720);
        assert!(s.sizes().is_err());
        assert!(!g.busy());
    }
    #[test]
    fn initialization_latest_static_and_busy_new_original() {
        let g = Gate::default();
        let (open, wait) = mpsc::sync_channel(0);
        let mut w = Worker::start(&g, spec(), move || {
            wait.recv().unwrap();
            Ok(Fake(Effective::Gpu(7)))
        })
        .unwrap();
        assert_eq!(w.offer(1), Offer::WaitForInit);
        assert_eq!(w.offer(2), Offer::WaitForInit);
        open.send(()).unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        assert_eq!(w.offer(2), Offer::Submit); // no new motion needed
        let mut s = stamp(2);
        s.captured -= Duration::from_secs(1); // freshly re-read identical source
        assert!(w.submit(s, &[7, 0, 0], Instant::now()));
        assert_eq!(w.offer(2), Offer::AlreadyHandled);
        assert_eq!(w.offer(3), Offer::Retire); // don't hide newer original
        assert!(w.pending());
    }
    #[test]
    fn expired_completed_result_never_exposed() {
        let g = Gate::default();
        let mut w = Worker::start(&g, spec(), || Ok(Fake(Effective::Gpu(7)))).unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        let s = stamp(1);
        assert!(w.submit(s, &[1, 2, 3], Instant::now()));
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            match w.poll(1, s.deadline) {
                Poll::Discarded => break,
                Poll::ExpiredPending => {}
                _ => panic!(),
            };
            assert!(Instant::now() < end);
            thread::yield_now();
        }
    }
    struct Block {
        entered: mpsc::SyncSender<()>,
        exit: mpsc::Receiver<()>,
    }
    impl Backend<u8> for Block {
        fn render(&mut self, _: &[u8], _: &mut [u8]) -> Result<Effective<u8>, String> {
            self.entered.send(()).unwrap();
            self.exit.recv().unwrap();
            Ok(Effective::Gpu(7))
        }
    }
    #[test]
    fn expired_and_retired_worker_holds_gate() {
        let g = Gate::default();
        let (entered, seen) = mpsc::sync_channel(0);
        let (exit, wait) = mpsc::sync_channel(0);
        let mut w = Worker::start(&g, spec(), move || {
            Ok(Block {
                entered,
                exit: wait,
            })
        })
        .unwrap();
        assert!(matches!(await_poll(&mut w, 1), Poll::Idle));
        let s = stamp(1);
        assert!(w.submit(s, &[9, 0, 0], Instant::now()));
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(w.poll(1, s.deadline), Poll::ExpiredPending));
        drop(w);
        assert!(g.busy());
        assert!(Worker::start(&g, spec(), || Ok(Fake(Effective::Gpu(7)))).is_err());
        exit.send(()).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        while g.busy() {
            assert!(Instant::now() < end);
            thread::yield_now()
        }
    }
}
