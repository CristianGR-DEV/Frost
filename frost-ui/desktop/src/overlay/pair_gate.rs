//! Single asynchronous interpolation handoff for a Cadenced owner.
//! This is NOT a cadence planner, worker, GPU allocator or presentation API.
//! The owner retains existing Planner / queued originals and polls them even
//! while the worker is busy. The worker must acknowledge only after its GPU
//! resources are safe to reuse; a fence timeout alone is not acknowledgement.
use frost_frame_stats::{cadence::Slot, Kind};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tag {
    pub epoch: u64,
    pub serial: u64,
    pub slot: Slot,
}

#[derive(Clone, Copy)]
struct Epoch {
    id: u64,
    bytes: usize,
}

struct Pending {
    tag: Tag,
    cancel: Arc<AtomicBool>,
    bytes: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reject {
    Closed,
    Stopped,
    Busy,
    InvalidExtent,
    MemoryLimit,
    InvalidSlot,
    SlotAlreadyOffered,
    WrongLength,
    Expired,
    Cancelled,
    SlotGone,
    Foreign,
    WorkerSkipped,
    EndpointDuplicate,
    IdExhausted,
}

/// The gate bounds retained pair memory, not GPU pool or transient decoding
/// memory. Owner must reserve this allowance *within* its total CPU image cap
/// and include the accepted Ready image in its existing intermediate cache.
pub struct PairGate {
    limit: usize,
    current: Option<Epoch>,
    epoch: u64,
    serial: u64,
    last_offered: Option<Duration>,
    pending: Option<Pending>,
    closed: bool,
}

impl PairGate {
    pub fn new(max_retained_bytes: usize) -> Self {
        Self {
            limit: max_retained_bytes,
            current: None,
            epoch: 0,
            serial: 0,
            last_offered: None,
            pending: None,
            closed: false,
        }
    }

    /// When changing surface, geometry, processing size, policy or clock,
    /// cancel old work without claiming its resources have been released.
    pub fn start(&mut self, size: (u32, u32)) -> Result<u64, Reject> {
        if self.closed {
            return Err(Reject::Closed);
        }
        let bytes = (size.0 as usize)
            .checked_mul(size.1 as usize)
            .and_then(|pixels| pixels.checked_mul(3))
            .filter(|&bytes| bytes > 0)
            .ok_or(Reject::InvalidExtent)?;
        let reservation = bytes.checked_mul(3).ok_or(Reject::MemoryLimit)?;
        if reservation > self.limit {
            return Err(Reject::MemoryLimit);
        }
        let epoch = self.epoch.checked_add(1).ok_or(Reject::IdExhausted)?;
        self.stop();
        self.epoch = epoch;
        self.last_offered = None;
        self.current = Some(Epoch { id: epoch, bytes });
        Ok(epoch)
    }

    /// Cooperative cancellation: old job still owns its sources and its
    /// possible result. Neither stop nor start releases a GPU fence.
    pub fn stop(&mut self) {
        self.current = None;
        self.cancel_pending();
    }

    pub fn close(&mut self) {
        self.stop();
        self.closed = true;
    }

    pub fn cancel_pending(&self) {
        if let Some(p) = &self.pending {
            p.cancel.store(true, Ordering::Release);
        }
    }

    pub fn epoch(&self) -> Option<u64> {
        self.current.map(|epoch| epoch.id)
    }

    pub fn in_flight(&self) -> bool {
        self.pending.is_some()
    }

    pub fn reserved_bytes(&self) -> usize {
        self.pending.as_ref().map_or(0, |p| p.bytes)
    }

    /// No waiting, no queued catch-up. Only offer a still-planned GENERATED
    /// slot. Owner supplies a deadline with measured copy reserves already
    /// subtracted; slot.due alone would leave no time for the owner copy.
    pub fn try_start(
        &mut self,
        slot: Slot,
        now: Duration,
        deadline: Duration,
        left: Arc<[u8]>,
        right: Arc<[u8]>,
    ) -> Result<Job, Reject> {
        if self.closed {
            return Err(Reject::Closed);
        }
        let epoch = self.current.ok_or(Reject::Stopped)?;
        if self.pending.is_some() {
            return Err(Reject::Busy);
        }
        if slot.kind != Kind::Generated
            || slot.left >= slot.right
            || !slot.fraction.is_finite()
            || !(0.0..1.0).contains(&slot.fraction)
            || slot.fraction == 0.0
            || slot.right > now
        {
            return Err(Reject::InvalidSlot);
        }
        if now >= deadline || deadline > slot.due {
            return Err(Reject::Expired);
        }
        if left.len() != epoch.bytes || right.len() != epoch.bytes {
            return Err(Reject::WrongLength);
        }
        if self.last_offered.is_some_and(|due| slot.due <= due) {
            return Err(Reject::SlotAlreadyOffered);
        }
        let serial = self.serial.checked_add(1).ok_or(Reject::IdExhausted)?;
        self.serial = serial;
        self.last_offered = Some(slot.due);
        let tag = Tag {
            epoch: epoch.id,
            serial,
            slot,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        // start() proved this multiplication fits.
        self.pending = Some(Pending {
            tag,
            cancel: cancel.clone(),
            bytes: epoch.bytes * 3,
        });
        Ok(Job {
            tag,
            started_at: now,
            deadline,
            left,
            right,
            cancel,
        })
    }

    /// Owner consumes exactly one acknowledgement from its worker. A future
    /// or foreign reply never clears a newer reservation. Check the existing
    /// Planner again; it may preempt a generated slot after dispatch.
    pub fn complete(
        &mut self,
        result: Acknowledgement,
        now: Duration,
        slot_pending: impl FnOnce(Slot) -> bool,
    ) -> Result<Ready, Reject> {
        let job = &result.job;
        if !self
            .pending
            .as_ref()
            .is_some_and(|p| p.tag == job.tag && Arc::ptr_eq(&p.cancel, &job.cancel))
        {
            return Err(Reject::Foreign);
        }
        // Only a matching acknowledgment releases the occupied handoff.
        self.pending = None;
        if self.closed
            || self.current.map(|epoch| epoch.id) != Some(job.tag.epoch)
            || job.cancelled()
        {
            return Err(Reject::Cancelled);
        }
        if result.finished_at < job.started_at || result.finished_at > now || now >= job.deadline {
            return Err(Reject::Expired);
        }
        if !slot_pending(job.tag.slot) {
            return Err(Reject::SlotGone);
        }
        Ok(Ready {
            tag: job.tag,
            pixels: result.pixels?,
        })
    }
}

/// Non-cloneable request; only the GPU owner sees its input pair.
/// Arc references are cheap to transfer; never copy all source pixels again.
pub struct Job {
    tag: Tag,
    started_at: Duration,
    deadline: Duration,
    left: Arc<[u8]>,
    right: Arc<[u8]>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn tag(&self) -> Tag {
        self.tag
    }
    pub fn deadline(&self) -> Duration {
        self.deadline
    }
    pub fn sources(&self) -> (&[u8], &[u8]) {
        (&self.left, &self.right)
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// Call on worker only AFTER GPU completion/reclamation, including late
    /// timeout cleanup. The returned acknowledgement owns the job until the
    /// owner receives it. Endpoint scans happen off the capture owner thread.
    /// No successful image is manufactured from a skip.
    pub fn acknowledge(self, finished_at: Duration, pixels: Option<Vec<u8>>) -> Acknowledgement {
        let pixels = if self.cancelled() {
            Err(Reject::Cancelled)
        } else if finished_at < self.started_at || finished_at >= self.deadline {
            Err(Reject::Expired)
        } else {
            match pixels {
                None => Err(Reject::WorkerSkipped),
                Some(p) if p.len() != self.left.len() => Err(Reject::WrongLength),
                Some(p)
                    if p.as_slice() == self.left.as_ref()
                        || p.as_slice() == self.right.as_ref() =>
                {
                    Err(Reject::EndpointDuplicate)
                }
                Some(p) => Ok(Arc::<[u8]>::from(p)),
            }
        };
        Acknowledgement {
            job: self,
            finished_at,
            pixels,
        }
    }
}

pub struct Acknowledgement {
    job: Job,
    finished_at: Duration,
    pixels: Result<Arc<[u8]>, Reject>,
}

pub struct Ready {
    pub tag: Tag,
    pub pixels: Arc<[u8]>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use frost_frame_stats::cadence::{Config, Mode, Planner};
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
    fn generated(p: &Planner) -> Slot {
        p.queued().find(|s| s.kind == Kind::Generated).unwrap()
    }
    fn gate() -> PairGate {
        let mut g = PairGate::new(9);
        g.start((1, 1)).unwrap();
        g
    }
    fn job(g: &mut PairGate, slot: Slot) -> Result<Job, Reject> {
        g.try_start(
            slot,
            ms(40),
            ms(65),
            Arc::from([0, 0, 0]),
            Arc::from([100, 100, 100]),
        )
    }

    #[test]
    fn actual_planner_originals_continue_while_job_is_busy() {
        let mut p = plan();
        let slot = generated(&p);
        let mut g = gate();
        let pending = job(&mut g, slot).unwrap();
        assert!(matches!(job(&mut g, slot), Err(Reject::Busy)));
        assert_eq!(g.reserved_bytes(), 9);
        let a = p.poll(ms(50)).unwrap();
        assert_eq!((a.kind, a.left), (Kind::Real, ms(0)));
        assert_eq!(p.poll(ms(70)).unwrap().kind, Kind::Generated);
        let b = p.poll(ms(90)).unwrap();
        assert_eq!((b.kind, b.left), (Kind::Real, ms(40)));
        assert!(matches!(
            g.complete(pending.acknowledge(ms(91), None), ms(91), |_| false),
            Err(Reject::Expired)
        ));
        assert!(!g.in_flight());
        assert_eq!(g.reserved_bytes(), 0);
        assert_eq!(p.drop_counts().queued_real, 0);
        assert_eq!(p.drop_counts().rejected_real, 0);
    }

    #[test]
    fn successful_handoff_only_for_live_exact_slot() {
        let p = plan();
        let slot = generated(&p);
        let mut g = gate();
        let j = job(&mut g, slot).unwrap();
        assert_eq!(j.sources(), (&[0, 0, 0][..], &[100, 100, 100][..]));
        assert_eq!(j.deadline(), ms(65));
        let result = j.acknowledge(ms(55), Some(vec![50; 3]));
        assert!(g.in_flight()); // finished worker, acknowledgement not consumed.
        let ready = g
            .complete(result, ms(56), |s| p.queued().any(|q| q == s))
            .unwrap();
        assert_eq!(ready.tag.slot, slot);
        assert_eq!(ready.pixels.as_ref(), &[50; 3]);
        assert!(!g.in_flight());
        assert!(matches!(job(&mut g, slot), Err(Reject::SlotAlreadyOffered)));
        g.start((1, 1)).unwrap();
        let j = job(&mut g, slot).unwrap();
        assert!(matches!(
            g.complete(j.acknowledge(ms(55), Some(vec![50; 3])), ms(56), |_| false),
            Err(Reject::SlotGone)
        ));
        g.start((1, 1)).unwrap();
        let j = job(&mut g, slot).unwrap();
        assert!(matches!(
            g.complete(j.acknowledge(ms(57), Some(vec![50; 3])), ms(56), |_| true),
            Err(Reject::Expired)
        ));
    }

    #[test]
    fn epoch_change_keeps_old_reserved_until_matching_acknowledgement() {
        let slot = generated(&plan());
        let mut g = gate();
        let old = job(&mut g, slot).unwrap();
        assert_eq!(old.tag().epoch, 1);
        assert_eq!(g.start((1, 1)), Ok(2));
        assert!(old.cancelled());
        assert_eq!(g.reserved_bytes(), 9);
        assert!(matches!(job(&mut g, slot), Err(Reject::Busy)));
        assert!(matches!(
            g.complete(old.acknowledge(ms(55), None), ms(5), |_| true),
            Err(Reject::Cancelled)
        ));
        assert_eq!(g.reserved_bytes(), 0);
        let new = job(&mut g, slot).unwrap();
        assert_eq!(new.tag().epoch, 2);
        // Same serial/epoch/slot from a separate gate cannot release a job.
        let mut other = gate();
        let foreign_old = job(&mut other, slot).unwrap();
        // Complete foreign first to match new serial and then epoch too.
        let f = foreign_old.acknowledge(ms(55), None);
        let _ = other.complete(f, ms(56), |_| true);
        other.start((1, 1)).unwrap();
        let foreign_new = job(&mut other, slot).unwrap();
        assert_eq!(foreign_new.tag(), new.tag());
        assert!(matches!(
            g.complete(foreign_new.acknowledge(ms(55), None), ms(56), |_| true),
            Err(Reject::Foreign)
        ));
        assert!(g.in_flight());
        g.stop();
        assert!(new.cancelled());
        assert!(matches!(job(&mut g, slot), Err(Reject::Stopped)));
        assert!(matches!(
            g.complete(new.acknowledge(ms(55), None), ms(56), |_| true),
            Err(Reject::Cancelled)
        ));
        g.close();
        assert_eq!(g.start((1, 1)), Err(Reject::Closed));
    }

    #[test]
    fn no_stale_duplicate_or_invalid_pixels() {
        let slot = generated(&plan());
        let mut g = gate();
        for (value, expected) in [
            (vec![0; 3], Reject::EndpointDuplicate),
            (vec![100; 3], Reject::EndpointDuplicate),
            (vec![50; 2], Reject::WrongLength),
        ] {
            g.start((1, 1)).unwrap();
            let j = job(&mut g, slot).unwrap();
            assert!(
                matches!(g.complete(j.acknowledge(ms(55), Some(value)), ms(56), |_| true),
                Err(err) if err == expected)
            );
        }
        g.start((1, 1)).unwrap();
        let j = job(&mut g, slot).unwrap();
        assert!(matches!(
            g.complete(j.acknowledge(ms(55), None), ms(56), |_| true),
            Err(Reject::WorkerSkipped)
        ));
        assert!(matches!(
            g.try_start(slot, ms(65), ms(65), Arc::from([0; 3]), Arc::from([100; 3])),
            Err(Reject::Expired)
        ));
        let mut real = slot;
        real.kind = Kind::Real;
        assert!(matches!(job(&mut g, real), Err(Reject::InvalidSlot)));
        assert!(matches!(
            g.try_start(slot, ms(39), ms(65), Arc::from([0; 3]), Arc::from([100; 3])),
            Err(Reject::InvalidSlot)
        ));
    }

    #[test]
    fn memory_reservation_is_bounded_and_invalid_start_keeps_epoch() {
        let mut g = PairGate::new(8);
        assert_eq!(g.start((1, 1)), Err(Reject::MemoryLimit));
        let mut g = gate();
        assert_eq!(g.start((2, 1)), Err(Reject::MemoryLimit));
        assert_eq!(g.start((0, 1)), Err(Reject::InvalidExtent));
        assert_eq!(g.start((u32::MAX, u32::MAX)), Err(Reject::InvalidExtent));
        let j = job(&mut g, generated(&plan())).unwrap();
        assert_eq!(j.tag().epoch, 1);
        assert_eq!(g.reserved_bytes(), 9);
        g.cancel_pending();
        assert!(j.cancelled());
    }
}
