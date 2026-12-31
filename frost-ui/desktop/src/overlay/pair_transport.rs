//! Single-job handoff between the existing Cadenced owner and a processor.
//! The owner never waits, sends X11 requests only itself, and does not join
//! a worker during capture. The worker may block on its input channel; it
//! must return from processing only when its device resources are fence-safe.
use super::pair_gate::{Acknowledgement, Job, PairGate, Ready, Reject, Tag};
use frost_frame_stats::cadence::Slot;
use std::{
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    time::{Duration, Instant},
};

struct Work<C> {
    job: Job,
    epoch_origin: Instant,
    context: C,
}

struct Reply<R> {
    tag: Tag,
    acknowledgement: Acknowledgement,
    report: Option<R>,
}

/// No JoinHandle here: the transport owner may never wait for the worker.
/// Dropping the owner disconnects both channels. Call shutdown with the
/// PairGate first to signal in-flight cooperative cancellation.
pub struct Owner<C, R> {
    inbox: Option<SyncSender<Work<C>>>,
    replies: Option<Receiver<Reply<R>>>,
}

/// Move this into the thread which owns the GPU/device. A device-open
/// failure can drop it without running serve; the owner then detects loss.
pub struct Endpoint<C, R> {
    inbox: Receiver<Work<C>>,
    replies: SyncSender<Reply<R>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferError {
    Full,
    Disconnected,
}

pub enum Poll<R> {
    Empty,
    /// Report only belongs to the current, matching job epoch. A skipped
    /// output may still carry a valid wall/GPU cost observation.
    Finished {
        tag: Tag,
        ready: Result<Ready, Reject>,
        report: Option<R>,
    },
    Disconnected,
}

/// Both channels have one slot. PairGate bounds work independently of the
/// channels: a result waiting to be received still occupies the gate.
pub fn channel<C, R>() -> (Owner<C, R>, Endpoint<C, R>) {
    let (to_worker, from_owner) = mpsc::sync_channel(1);
    let (to_owner, from_worker) = mpsc::sync_channel(1);
    (
        Owner {
            inbox: Some(to_worker),
            replies: Some(from_worker),
        },
        Endpoint {
            inbox: from_owner,
            replies: to_owner,
        },
    )
}

impl<C, R> Owner<C, R> {
    /// Caller already reserved Job with PairGate. A rejected try_send returns
    /// its own unsent Job; it never ran, so release exactly that reservation.
    pub fn try_submit(
        &mut self,
        gate: &mut PairGate,
        job: Job,
        epoch_origin: Instant,
        context: C,
    ) -> Result<(), OfferError> {
        let work = Work {
            job,
            epoch_origin,
            context,
        };
        let rejected = match self.inbox.as_ref() {
            Some(tx) => match tx.try_send(work) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(work)) => (OfferError::Full, work),
                Err(TrySendError::Disconnected(work)) => (OfferError::Disconnected, work),
            },
            None => (OfferError::Disconnected, work),
        };
        let (error, work) = rejected;
        if error == OfferError::Disconnected {
            self.shutdown(gate);
        }
        let now = work.epoch_origin.elapsed();
        // This acknowledgement is safe without consulting a fence because
        // try_send returned the unsent work. Do not retry the same slot.
        let _ = gate.complete(work.job.acknowledge(now, None), now, |_| false);
        Err(error)
    }

    /// One iteration, never wait. Use the same epoch-local monotonic clock
    /// that was passed to PairGate::try_start. Owner must poll Planner and
    /// handle originals independently, even on Empty/Disconnected.
    pub fn try_poll(
        &mut self,
        gate: &mut PairGate,
        now: Duration,
        slot_pending: impl FnOnce(Slot) -> bool,
    ) -> Poll<R> {
        let Some(replies) = self.replies.as_ref() else { return Poll::Disconnected; };
        match replies.try_recv() {
            Ok(reply) => {
                let ready = gate.complete(reply.acknowledgement, now, slot_pending);
                let current = gate.epoch() == Some(reply.tag.epoch)
                    && !matches!(&ready, Err(Reject::Foreign | Reject::Cancelled));
                Poll::Finished {
                    tag: reply.tag,
                    ready,
                    report: current.then_some(reply.report).flatten(),
                }
            }
            Err(TryRecvError::Empty) => Poll::Empty,
            Err(TryRecvError::Disconnected) => {
                // A lost worker is not proof its fence was reclaimed. Close,
                // hold any unknown reservation, and continue originals-only.
                self.shutdown(gate);
                Poll::Disconnected
            }
        }
    }

    /// Final close. For a surface/epoch change use gate.stop/start instead,
    /// keeping this transport and its old pending reservation alive.
    /// No waiting: even a stalled processor cannot block capture teardown.
    pub fn shutdown(&mut self, gate: &mut PairGate) {
        gate.close();
        self.inbox.take();
    }

    /// Final discard when this owner will never poll again. Dropping queued
    /// replies releases CPU payloads, not the unknown GPU reservation.
    pub fn shutdown_discard(&mut self, gate: &mut PairGate) {
        self.shutdown(gate);
        self.replies.take();
    }
}

impl<C, R> Endpoint<C, R> {
    /// Invoke on the worker thread after device setup. Process must honour
    /// cancellation where possible and MUST NOT return while resources are
    /// still in use, including timeout paths. No X11 or owner calls here.
    pub fn serve(self, process: impl FnMut(&Job, C) -> (Option<Vec<u8>>, R)) {
        self.serve_with_clock(process, |origin| origin.elapsed());
    }

    /// The real worker must use this path. Ok means resources are safe to
    /// acknowledge (including an intentional Skip). Err is fatal: exit the
    /// worker without acknowledgement or report, leaving reservation unknown
    /// on the owner. Never translate a device/fence error into a fake Skip.
    pub fn serve_fallible<E>(
        self,
        process: impl FnMut(&Job, C) -> Result<(Option<Vec<u8>>, R), E>,
    ) -> Result<(), E> {
        self.serve_fallible_with_clock(process, |origin| origin.elapsed())
    }

    // Injectable clock for deterministic pure tests. Production uses the
    // exact Instant from the owner, not a second clock or a guessed FPS.
    pub(super) fn serve_with_clock(
        self,
        mut process: impl FnMut(&Job, C) -> (Option<Vec<u8>>, R),
        clock: impl FnMut(Instant) -> Duration,
    ) {
        let result: Result<(), std::convert::Infallible> =
            self.serve_fallible_with_clock(|job, context| Ok(process(job, context)), clock);
        match result {
            Ok(()) => {}
            Err(never) => match never {},
        }
    }

    fn serve_fallible_with_clock<E>(
        self,
        mut process: impl FnMut(&Job, C) -> Result<(Option<Vec<u8>>, R), E>,
        mut clock: impl FnMut(Instant) -> Duration,
    ) -> Result<(), E> {
        while let Ok(Work {
            job,
            epoch_origin,
            context,
        }) = self.inbox.recv()
        {
            let tag = job.tag();
            let (pixels, report) = if job.cancelled() || clock(epoch_origin) >= job.deadline() {
                (None, None)
            } else {
                let (pixels, report) = process(&job, context)?;
                (pixels, Some(report))
            };
            let acknowledgement = job.acknowledge(clock(epoch_origin), pixels);
            // Capacity one + one gate = at most one pending acknowledgement.
            // Full signals an invariant violation; disconnect, do not block
            // worker teardown or silently send this result to another epoch.
            if self
                .replies
                .try_send(Reply {
                    tag,
                    acknowledgement,
                    report,
                })
                .is_err()
            {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frost_frame_stats::{
        cadence::{Config, Mode, Planner},
        Kind,
    };
    use std::{sync::Arc, thread};
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn plan() -> Planner {
        let mut p = Planner::new(Config {
            mode: Mode::X2,
            refresh_hz: 60,
            min_source_fps: 20,
            delay: ms(50),
            capacity: 24,
        })
        .unwrap();
        assert!(p.push(ms(0), false));
        assert!(p.push(ms(40), false));
        p
    }
    fn slot(p: &Planner) -> Slot {
        p.queued().find(|s| s.kind == Kind::Generated).unwrap()
    }
    fn gate() -> PairGate {
        let mut gate = PairGate::new(9);
        gate.start((1, 1)).unwrap();
        gate
    }
    fn make_job(gate: &mut PairGate, slot: Slot, now: Duration, deadline: Duration) -> Job {
        gate.try_start(
            slot,
            now,
            deadline,
            Arc::from([0, 0, 0]),
            Arc::from([100, 100, 100]),
        )
        .unwrap()
    }
    // Test harness only: bounded wait for background result, never in owner
    // API. No sleep ordering; condition is worker reply or disconnection.
    fn await_reply<C, R>(
        owner: &mut Owner<C, R>,
        gate: &mut PairGate,
        now: Duration,
        pending: impl Fn(Slot) -> bool,
    ) -> Poll<R> {
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            let result = owner.try_poll(gate, now, &pending);
            if !matches!(result, Poll::Empty) {
                return result;
            }
            assert!(
                Instant::now() < limit,
                "worker did not produce expected reply"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn slow_worker_does_not_block_original_scheduler() {
        let mut planner = plan();
        let slot = slot(&planner);
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<Receiver<()>, u32>();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            endpoint.serve_with_clock(
                |job, release| {
                    entered_tx.send(job.tag()).unwrap();
                    release.recv_timeout(Duration::from_secs(3)).unwrap();
                    (Some(vec![50; 3]), 17)
                },
                |_| ms(55),
            )
        });
        let job = make_job(&mut gate, slot, ms(40), ms(65));
        owner
            .try_submit(&mut gate, job, Instant::now(), release_rx)
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(
            owner.try_poll(&mut gate, ms(50), |_| true),
            Poll::Empty
        ));
        assert!(gate.in_flight());
        assert_eq!(planner.poll(ms(50)).unwrap().kind, Kind::Real);
        // Generated turn has no ready pixels; it would be recorded as a
        // renderer drop, never copied. Original scheduler keeps progressing.
        assert_eq!(planner.poll(ms(70)).unwrap().kind, Kind::Generated);
        assert_eq!(planner.poll(ms(90)).unwrap().kind, Kind::Real);
        release_tx.send(()).unwrap();
        match await_reply(&mut owner, &mut gate, ms(90), |_| false) {
            Poll::Finished {
                ready: Err(Reject::Expired),
                report: Some(17),
                ..
            } => {}
            _ => panic!("late result was accepted or lost"),
        }
        assert!(!gate.in_flight());
        assert_eq!(gate.reserved_bytes(), 0);
        assert_eq!(planner.drop_counts().queued_real, 0);
        owner.shutdown(&mut gate);
        worker.join().unwrap();
    }

    #[test]
    fn stop_resume_drains_old_epoch_and_never_uses_its_report() {
        let slot = slot(&plan());
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<Option<Receiver<()>>, u64>();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            endpoint.serve_with_clock(
                |job, release| {
                    entered_tx.send(job.tag()).unwrap();
                    if let Some(rx) = release {
                        rx.recv_timeout(Duration::from_secs(3)).unwrap();
                    }
                    (Some(vec![50; 3]), job.tag().epoch)
                },
                |_| ms(55),
            )
        });
        let old = make_job(&mut gate, slot, ms(40), ms(65));
        let old_tag = old.tag();
        owner
            .try_submit(&mut gate, old, Instant::now(), Some(release_rx))
            .unwrap();
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            old_tag
        );
        gate.stop();
        assert_eq!(gate.start((1, 1)), Ok(2));
        assert!(gate.in_flight());
        assert!(matches!(
            gate.try_start(slot, ms(40), ms(65), Arc::from([0; 3]), Arc::from([100; 3])),
            Err(Reject::Busy)
        ));
        release_tx.send(()).unwrap();
        match await_reply(&mut owner, &mut gate, ms(56), |_| true) {
            Poll::Finished {
                tag,
                ready: Err(Reject::Cancelled),
                report: None,
            } => assert_eq!(tag, old_tag),
            _ => panic!("old epoch was accepted"),
        }
        assert_eq!(gate.reserved_bytes(), 0);
        let new = make_job(&mut gate, slot, ms(40), ms(65));
        let new_tag = new.tag();
        owner
            .try_submit(&mut gate, new, Instant::now(), None)
            .unwrap();
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            new_tag
        );
        match await_reply(&mut owner, &mut gate, ms(56), |_| true) {
            Poll::Finished {
                tag,
                ready: Ok(ready),
                report: Some(2),
            } => {
                assert_eq!(tag, new_tag);
                assert_eq!(ready.tag, new_tag);
                assert_eq!(ready.pixels.as_ref(), &[50; 3]);
            }
            _ => panic!("new epoch did not recover"),
        }
        owner.shutdown(&mut gate);
        worker.join().unwrap();
    }

    #[test]
    fn disconnected_before_send_releases_only_unsent_job() {
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<(), ()>();
        drop(endpoint);
        let job = make_job(&mut gate, slot(&plan()), ms(40), ms(65));
        assert_eq!(
            owner.try_submit(&mut gate, job, Instant::now(), ()),
            Err(OfferError::Disconnected)
        );
        assert_eq!(gate.reserved_bytes(), 0);
        assert!(!gate.in_flight());
        assert_eq!(gate.start((1, 1)), Err(Reject::Closed));
        assert!(matches!(
            owner.try_poll(&mut gate, ms(41), |_| true),
            Poll::Disconnected
        ));
    }

    #[test]
    fn disconnected_after_send_does_not_invent_reclamation() {
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<(), ()>();
        let job = make_job(&mut gate, slot(&plan()), ms(40), ms(65));
        owner
            .try_submit(&mut gate, job, Instant::now(), ())
            .unwrap();
        // Simulates losing the worker before a safe acknowledgement. A real
        // device may still hold resources; never pretend the fence completed.
        drop(endpoint);
        assert!(matches!(
            owner.try_poll(&mut gate, ms(41), |_| true),
            Poll::Disconnected
        ));
        assert!(gate.in_flight());
        assert_eq!(gate.reserved_bytes(), 9);
        assert_eq!(gate.start((1, 1)), Err(Reject::Closed));
    }

    #[test]
    fn fatal_processor_error_disconnects_without_ack_or_report() {
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<(), ()>();
        let worker = thread::spawn(move || {
            endpoint.serve_fallible_with_clock(|_, ()| Err("device lost"), |_| ms(55))
        });
        let job = make_job(&mut gate, slot(&plan()), ms(40), ms(65));
        owner
            .try_submit(&mut gate, job, Instant::now(), ())
            .unwrap();
        assert!(matches!(
            await_reply(&mut owner, &mut gate, ms(56), |_| true),
            Poll::Disconnected
        ));
        assert_eq!(worker.join().unwrap(), Err("device lost"));
        assert!(gate.in_flight());
        assert_eq!(gate.reserved_bytes(), 9);
        assert_eq!(gate.start((1, 1)), Err(Reject::Closed));
    }

    #[test]
    fn panicked_processor_disconnects_without_a_fake_acknowledgement() {
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<(), ()>();
        let worker = thread::spawn(move || {
            endpoint.serve_with_clock(|_, ()| panic!("fake worker lost"), |_| ms(55));
        });
        let job = make_job(&mut gate, slot(&plan()), ms(40), ms(65));
        owner
            .try_submit(&mut gate, job, Instant::now(), ())
            .unwrap();
        assert!(matches!(
            await_reply(&mut owner, &mut gate, ms(56), |_| true),
            Poll::Disconnected
        ));
        assert_eq!(gate.reserved_bytes(), 9);
        assert!(gate.in_flight());
        assert_eq!(gate.start((1, 1)), Err(Reject::Closed));
        assert!(worker.join().is_err());
    }

    #[test]
    fn full_channel_returns_unsent_reservation_without_wait() {
        // Deliberately use two gates to exercise the defensive Full branch.
        // Production gives Owner one gate for its entire life.
        let mut a = gate();
        let mut b = gate();
        let (mut owner, endpoint) = channel::<(), ()>();
        let slot = slot(&plan());
        let job = make_job(&mut a, slot, ms(40), ms(65));
        owner.try_submit(&mut a, job, Instant::now(), ()).unwrap();
        let job = make_job(&mut b, slot, ms(40), ms(65));
        assert_eq!(
            owner.try_submit(&mut b, job, Instant::now(), ()),
            Err(OfferError::Full)
        );
        assert_eq!(b.reserved_bytes(), 0);
        assert_eq!(a.reserved_bytes(), 9);
        let worker = thread::spawn(move || {
            endpoint.serve_with_clock(|_, ()| (Some(vec![50; 3]), ()), |_| ms(55))
        });
        assert!(matches!(
            await_reply(&mut owner, &mut a, ms(56), |_| true),
            Poll::Finished {
                ready: Ok(_),
                report: Some(()),
                ..
            }
        ));
        owner.shutdown(&mut a);
        worker.join().unwrap();
    }

    #[test]
    fn shutdown_cancels_queued_job_without_processor_or_join() {
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<(), ()>();
        let job = make_job(&mut gate, slot(&plan()), ms(40), ms(65));
        owner
            .try_submit(&mut gate, job, Instant::now(), ())
            .unwrap();
        owner.shutdown(&mut gate);
        assert!(gate.in_flight());
        let worker = thread::spawn(move || {
            endpoint.serve_with_clock(
                |_, ()| panic!("cancelled queued job should never process"),
                |_| ms(55),
            )
        });
        assert!(matches!(
            await_reply(&mut owner, &mut gate, ms(56), |_| true),
            Poll::Finished {
                ready: Err(Reject::Cancelled),
                report: None,
                ..
            }
        ));
        assert_eq!(gate.reserved_bytes(), 0);
        worker.join().unwrap();
    }

    #[test]
    fn final_discard_releases_queued_reply_without_claiming_reclamation() {
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<(), Arc<()>>();
        let job = make_job(&mut gate, slot(&plan()), ms(40), ms(65));
        owner.try_submit(&mut gate, job, Instant::now(), ()).unwrap();
        let work = endpoint.inbox.try_recv().unwrap();
        let report = Arc::new(());
        let weak = Arc::downgrade(&report);
        let tag = work.job.tag();
        let reply = Reply {
            tag,
            acknowledgement: work.job.acknowledge(ms(55), Some(vec![50; 3])),
            report: Some(report),
        };
        assert!(endpoint.replies.try_send(reply).is_ok());
        assert!(weak.upgrade().is_some());
        owner.shutdown_discard(&mut gate);
        assert!(weak.upgrade().is_none());
        assert!(gate.in_flight());
        assert!(gate.reserved_bytes() > 0);
        assert!(matches!(owner.try_poll(&mut gate, ms(56), |_| true), Poll::Disconnected));
    }

    #[test]
    fn same_epoch_returns_strictly_ordered_pair_ids_and_no_queued_catchup() {
        let mut planner = plan();
        let first = slot(&planner);
        assert!(planner.push(ms(80), false));
        let second = planner
            .queued()
            .filter(|s| s.kind == Kind::Generated)
            .last()
            .unwrap();
        let mut gate = gate();
        let (mut owner, endpoint) = channel::<u32, u32>();
        let worker = thread::spawn(move || {
            let mut times = [ms(50), ms(55), ms(90), ms(95)].into_iter();
            endpoint.serve_with_clock(
                |_, marker| (Some(vec![50; 3]), marker),
                |_| times.next().unwrap(),
            );
        });
        let mut prev = 0;
        for (slot, start, deadline, done, marker) in
            [(first, 40, 65, 56, 1), (second, 80, 105, 96, 2)]
        {
            let job = make_job(&mut gate, slot, ms(start), ms(deadline));
            let tag = job.tag();
            assert!(tag.serial > prev);
            owner
                .try_submit(&mut gate, job, Instant::now(), marker)
                .unwrap();
            assert!(gate.in_flight());
            assert!(matches!(
                gate.try_start(
                    slot,
                    ms(start),
                    ms(deadline),
                    Arc::from([0; 3]),
                    Arc::from([100; 3])
                ),
                Err(Reject::Busy)
            ));
            match await_reply(&mut owner, &mut gate, ms(done), |_| true) {
                Poll::Finished {
                    tag: got,
                    ready: Ok(ready),
                    report: Some(report),
                } => {
                    assert_eq!(got, tag);
                    assert_eq!(ready.tag, tag);
                    assert_eq!(report, marker);
                    prev = got.serial;
                }
                _ => panic!("reply order/tag mismatch"),
            }
        }
        owner.shutdown(&mut gate);
        worker.join().unwrap();
    }
}
