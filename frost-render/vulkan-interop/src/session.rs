//! CPU-only session policy. The backend must serialize these transitions with
//! actual submissions; this module cannot manufacture completion evidence.
use crate::{FrameId, LeaseError, ScratchLease, ScratchState, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    GpuCandidate,
    CpuRgb,
    Original,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireError {
    Stopped,
    Busy,
    Stale,
    InvalidSource,
}

/// A new naming request, not the numerical XID of an old backing pixmap.
/// The backend allocates this serial after naming the selected window anew.
#[derive(Clone, Copy, Debug)]
pub struct FreshName {
    pub frame: FrameId,
    pub naming_serial: u64,
}

pub struct ScratchPool {
    target: Target,
    slots: Vec<ScratchLease>,
    last_sequence: Option<u64>,
    last_name: Option<u64>,
    stopped: bool,
}
impl ScratchPool {
    pub fn new(target: Target, count: usize) -> Option<Self> {
        if !(2..=3).contains(&count) {
            return None;
        }
        Some(Self {
            target,
            slots: (0..count)
                .map(|_| ScratchLease::new(target.target_epoch, target.geometry_epoch))
                .collect(),
            last_sequence: None,
            last_name: None,
            stopped: false,
        })
    }
    pub fn begin(&mut self, fresh: FreshName) -> Result<usize, AcquireError> {
        if self.stopped {
            return Err(AcquireError::Stopped);
        }
        if self.target.source != crate::Source::PrivateX11Copy {
            return Err(AcquireError::InvalidSource);
        }
        let f = fresh.frame;
        if (f.target_epoch, f.geometry_epoch)
            != (self.target.target_epoch, self.target.geometry_epoch)
            || self.last_sequence.is_some_and(|s| f.sequence <= s)
            || self.last_name.is_some_and(|s| fresh.naming_serial <= s)
        {
            return Err(AcquireError::Stale);
        }
        // Even a dropped sample consumes its name/sequence. No old pixmap retry.
        self.last_sequence = Some(f.sequence);
        self.last_name = Some(fresh.naming_serial);
        let i = self
            .slots
            .iter()
            .position(|s| s.state() == ScratchState::Free)
            .ok_or(AcquireError::Busy)?;
        self.slots[i]
            .begin_copy(f)
            .map_err(|_| AcquireError::Busy)?;
        Ok(i)
    }
    pub fn slot(&self, i: usize) -> Option<&ScratchLease> {
        self.slots.get(i)
    }
    fn slot_mut(&mut self, i: usize) -> Result<&mut ScratchLease, LeaseError> {
        self.slots.get_mut(i).ok_or(LeaseError::WrongState)
    }
    pub fn producer_submitted(&mut self, i: usize, f: FrameId) -> Result<(), LeaseError> {
        self.slot_mut(i)?.producer_submitted(f)
    }
    pub fn fence_exported(&mut self, i: usize, f: FrameId) -> Result<(), LeaseError> {
        self.slot_mut(i)?.acquire_fence_exported(f)
    }
    pub fn read_submitted(&mut self, i: usize, f: FrameId) -> Result<(), LeaseError> {
        self.slot_mut(i)?.gpu_read_submitted(f)
    }
    pub fn released(&mut self, i: usize, f: FrameId) -> Result<(), LeaseError> {
        self.slot_mut(i)?.gpu_read_completed_and_released(f)
    }
    pub fn abandoned_after_producer_idle(
        &mut self,
        i: usize,
        f: FrameId,
    ) -> Result<(), LeaseError> {
        self.slot_mut(i)?.abandoned_after_producer_idle(f)
    }
    pub fn stop(&mut self) {
        self.stopped = true;
        for slot in &mut self.slots {
            slot.retire();
        }
    }
    pub fn drained(&self) -> bool {
        self.stopped
            && self
                .slots
                .iter()
                .all(|s| s.state() == ScratchState::Retired)
    }
}

/// Times supplied by a monotonic clock, not wall time. Stall means hide the
/// overlay immediately. CPU fallback may display only after an eligible fresh
/// frame, never an old frame retained by the GPU worker.
pub struct Freshness {
    target: Target,
    timeout_ns: u64,
    last: Option<(FrameId, u64)>,
    route: Route,
}
impl Freshness {
    pub fn new(target: Target, timeout_ns: u64) -> Self {
        Self {
            target,
            timeout_ns,
            last: None,
            route: Route::Original,
        }
    }
    pub fn accept(&mut self, frame: FrameId, now: u64, route: Route) -> bool {
        if route == Route::Original
            || (frame.target_epoch, frame.geometry_epoch)
                != (self.target.target_epoch, self.target.geometry_epoch)
            || self
                .last
                .is_some_and(|(old, t)| frame.sequence <= old.sequence || now < t)
        {
            return false;
        }
        self.last = Some((frame, now));
        self.route = route;
        true
    }
    pub fn route_at(&mut self, now: u64) -> Route {
        if self
            .last
            .is_none_or(|(_, t)| now < t || now - t >= self.timeout_ns)
        {
            self.hide();
        }
        self.route
    }
    pub fn hide(&mut self) {
        self.route = Route::Original;
    }
    pub fn invalidate(&mut self, target: Target) {
        self.target = target;
        self.last = None;
        self.hide();
    }
}

/// CPU capture is already packed RGB8. GPU input is an opaque renderer-local
/// ticket, never a portable VkImage handle. Only valid while its lease lives.
pub enum RendererInput<'a, Ticket> {
    Rgb8 {
        frame: FrameId,
        extent: (u32, u32),
        pixels: &'a [u8],
    },
    Resident {
        frame: FrameId,
        extent: (u32, u32),
        ticket: &'a Ticket,
    },
}
#[derive(Clone, Copy, Debug, Default)]
pub struct StageSample {
    pub capture_cpu_ns: Option<u64>,
    pub producer_submission_wait_ns: Option<u64>,
    pub acquire_wait_ns: Option<u64>,
    pub convert_gpu_ns: Option<u64>,
    pub fg_gpu_ns: Option<u64>,
    pub scale_gpu_ns: Option<u64>,
    pub present_submit_cpu_ns: Option<u64>,
    pub cpu_readback_bytes: u64,
    pub cpu_upload_bytes: u64,
    pub dropped_busy: u64,
    pub dropped_stale: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target() -> Target {
        Target {
            target_epoch: 1,
            geometry_epoch: 2,
            extent: (640, 360),
            source: crate::Source::PrivateX11Copy,
        }
    }
    fn fresh(sequence: u64) -> FreshName {
        FreshName {
            frame: FrameId {
                target_epoch: 1,
                geometry_epoch: 2,
                sequence,
            },
            naming_serial: sequence,
        }
    }
    #[test]
    fn pool_never_reuses_before_release_and_consumes_dropped_source() {
        for count in 2..=3 {
            let mut p = ScratchPool::new(target(), count).unwrap();
            for i in 0..count {
                let a = fresh(i as u64 + 1);
                let slot = p.begin(a).unwrap();
                assert_eq!(slot, i);
                assert_eq!(p.fence_exported(slot, a.frame), Err(LeaseError::WrongState));
                p.producer_submitted(slot, a.frame).unwrap();
                p.fence_exported(slot, a.frame).unwrap();
                p.read_submitted(slot, a.frame).unwrap();
                assert_eq!(
                    p.abandoned_after_producer_idle(slot, a.frame),
                    Err(LeaseError::WrongState)
                );
            }
            let dropped = fresh(count as u64 + 1);
            assert_eq!(p.begin(dropped), Err(AcquireError::Busy));
            p.released(0, fresh(1).frame).unwrap();
            assert_eq!(p.begin(dropped), Err(AcquireError::Stale));
            let next = fresh(count as u64 + 2);
            assert_eq!(
                p.begin(FreshName {
                    naming_serial: 1,
                    ..next
                }),
                Err(AcquireError::Stale)
            );
            assert_eq!(p.begin(next), Ok(0));
            p.stop();
            assert!(!p.drained());
            assert_eq!(p.begin(fresh(99)), Err(AcquireError::Stopped));
            assert_eq!(
                p.producer_submitted(0, next.frame),
                Err(LeaseError::Retiring)
            );
            p.abandoned_after_producer_idle(0, next.frame).unwrap();
            for i in 1..count {
                p.released(i, fresh(i as u64 + 1).frame).unwrap();
            }
            assert!(p.drained());
        }
        assert!(ScratchPool::new(target(), 1).is_none());
    }
    #[test]
    fn watchdog_switch_requires_fresh_frame_and_resize_invalidates() {
        let t = target();
        let mut w = Freshness::new(t, 20);
        assert!(w.accept(fresh(1).frame, 10, Route::GpuCandidate));
        assert_eq!(w.route_at(29), Route::GpuCandidate);
        assert_eq!(w.route_at(30), Route::Original);
        assert!(!w.accept(fresh(1).frame, 31, Route::CpuRgb));
        assert!(w.accept(fresh(2).frame, 32, Route::CpuRgb));
        assert_eq!(w.route_at(32), Route::CpuRgb);
        w.invalidate(Target {
            geometry_epoch: 3,
            extent: (800, 450),
            ..t
        });
        assert!(!w.accept(fresh(3).frame, 35, Route::GpuCandidate));
        assert_eq!(w.route_at(35), Route::Original);
        assert!(w.accept(
            FrameId {
                geometry_epoch: 3,
                ..fresh(4).frame
            },
            36,
            Route::CpuRgb
        ));
        w.hide();
        assert_eq!(w.route_at(36), Route::Original);
    }
}
