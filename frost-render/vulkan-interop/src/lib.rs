//! CPU-only interop contract prototype; deliberately no X11, PipeWire or
//! Vulkan calls. A successful plan is not evidence that import will succeed.
#![forbid(unsafe_op_in_unsafe_fn)]
pub mod geometry;
pub mod preflight;
pub mod session;
#[cfg(all(feature = "x11-prototype", target_os = "linux"))]
pub mod x11_probe;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};

pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = (1_u64 << 56) - 1;

/// Initial supported format: DRM XR24 on little-endian XRGB8888.
/// Imported B8G8R8A8_UNORM view must ignore X and explicitly write alpha 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Xrgb8888,
}
impl Format {
    pub fn fourcc(self) -> u32 {
        u32::from_le_bytes(*b"XR24")
    }
    pub fn bytes_per_pixel(self) -> u64 {
        4
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X11Visual {
    pub depth: u8,
    pub bits_per_pixel: u8,
    pub lsb_first: bool,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
}
impl X11Visual {
    /// DRI3 depth/bpp alone are insufficient to establish channel order.
    /// Depth-32/alpha, HDR/10-bit, BGRX visual and big-endian remain unsupported.
    pub fn format(self) -> Result<Format, Reject> {
        if self.depth == 24
            && self.bits_per_pixel == 32
            && self.lsb_first
            && self.red_mask == 0x00ff0000
            && self.green_mask == 0x0000ff00
            && self.blue_mask == 0x000000ff
        {
            Ok(Format::Xrgb8888)
        } else {
            Err(Reject::Format)
        }
    }
}

/// Major/minor must be obtained from trusted DRM render-node identity
/// (not the dma-buf's anon-inode st_dev, vendor ID or enumeration index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmNode {
    pub major: u32,
    pub minor: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameId {
    pub target_epoch: u64,
    pub geometry_epoch: u64,
    pub sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Newly named *selected* window copied by X server into our private slot.
    PrivateX11Copy,
    /// Producer-owned frame from the explicitly granted ScreenCast node.
    AuthorizedPortalLease,
    /// An unrelated client can resubmit writes; snapshot fences cannot protect it.
    DirectForeignPixmap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Synchronization {
    /// Only Frost schedules X copies into this slot, gated by leases.
    PrivateImplicitBridge,
    /// Negotiated acquire/release timeline from the PipeWire producer.
    PortalTimeline,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plane {
    /// Byte offset in the DMA-BUF, not an X11 coordinate.
    pub offset: u64,
    pub row_pitch: u64,
    /// Independently queried DMA-BUF object size. Do not infer from stride.
    pub object_size: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub frame: FrameId,
    pub source: Source,
    pub synchronization: Synchronization,
    pub extent: (u32, u32),
    pub source_render_node: Option<DrmNode>,
    pub format: Format,
    pub modifier: u64,
    pub planes: Vec<Plane>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub target_epoch: u64,
    pub geometry_epoch: u64,
    pub extent: (u32, u32),
    pub source: Source,
}

/// A capability from real vkGetPhysicalDeviceFormat/ImageFormatProperties2
/// queries (not merely an extension string). This prototype accepts only
/// single memory-plane importable sampled images; disjoint/aux planes deferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModifierCapability {
    pub format: Format,
    pub modifier: u64,
    pub memory_planes: u32,
    pub sampled_image: bool,
    pub dma_buf_importable: bool,
    pub dedicated_only: bool,
}

#[derive(Clone, Debug)]
pub struct Capabilities {
    pub render_node: Option<DrmNode>,
    pub external_dma_buf: bool,
    pub external_memory_fd: bool,
    pub drm_format_modifier: bool,
    pub foreign_queue_ownership: bool,
    pub semaphore_sync_fd: bool,
    pub portal_timeline_bridge: bool,
    pub modifiers: Vec<ModifierCapability>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    UncoordinatedSource,
    WrongSource,
    StaleEpoch,
    Geometry,
    MissingSynchronization,
    MissingDeviceIdentity,
    DeviceMismatch,
    MissingCapability,
    Format,
    UnknownModifier,
    PlaneCount,
    ModifierUnsupported,
    MissingObjectSize,
    InvalidPlaneLayout,
    Overflow,
}

/// Validated metadata only. vkCreateImage, actual fd compatibility, memory
/// requirements/alignment, dedicated allocation and queue synchronization
/// still need to succeed. Never acquire from UNDEFINED and discard source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportPlan {
    pub frame: FrameId,
    pub format: Format,
    pub modifier: u64,
    pub extent: (u32, u32),
    pub plane_offset: u64,
    pub row_pitch: u64,
    pub object_size: u64,
    pub dedicated_only: bool,
}

pub fn validate(
    target: Target,
    candidate: &Candidate,
    caps: &Capabilities,
) -> Result<ImportPlan, Reject> {
    validate_extent(target, candidate, caps, (4096, 4096))
}

fn validate_extent(
    target: Target,
    candidate: &Candidate,
    caps: &Capabilities,
    max: (u32, u32),
) -> Result<ImportPlan, Reject> {
    if candidate.source == Source::DirectForeignPixmap {
        return Err(Reject::UncoordinatedSource);
    }
    if candidate.source != target.source {
        return Err(Reject::WrongSource);
    }
    if candidate.frame.target_epoch != target.target_epoch
        || candidate.frame.geometry_epoch != target.geometry_epoch
    {
        return Err(Reject::StaleEpoch);
    }
    let (w, h) = candidate.extent;
    if candidate.extent != target.extent || !(1..=max.0).contains(&w) || !(1..=max.1).contains(&h) {
        return Err(Reject::Geometry);
    }
    match (candidate.source, candidate.synchronization) {
        (Source::PrivateX11Copy, Synchronization::PrivateImplicitBridge) => {
            if !caps.semaphore_sync_fd {
                return Err(Reject::MissingCapability);
            }
        }
        (Source::AuthorizedPortalLease, Synchronization::PortalTimeline) => {
            if !caps.portal_timeline_bridge {
                return Err(Reject::MissingCapability);
            }
        }
        _ => return Err(Reject::MissingSynchronization),
    }
    let source_node = candidate
        .source_render_node
        .ok_or(Reject::MissingDeviceIdentity)?;
    let device_node = caps.render_node.ok_or(Reject::MissingDeviceIdentity)?;
    // Cross-device interop might exist, but is deliberately not attempted.
    if source_node != device_node {
        return Err(Reject::DeviceMismatch);
    }
    if !caps.external_dma_buf
        || !caps.external_memory_fd
        || !caps.drm_format_modifier
        || !caps.foreign_queue_ownership
    {
        return Err(Reject::MissingCapability);
    }
    if candidate.modifier == DRM_FORMAT_MOD_INVALID {
        return Err(Reject::UnknownModifier);
    }
    if candidate.planes.len() != 1 {
        return Err(Reject::PlaneCount);
    }
    let support = caps
        .modifiers
        .iter()
        .find(|m| m.format == candidate.format && m.modifier == candidate.modifier)
        .ok_or(Reject::ModifierUnsupported)?;
    if support.memory_planes != 1 {
        return Err(Reject::PlaneCount);
    }
    if !support.sampled_image || !support.dma_buf_importable {
        return Err(Reject::ModifierUnsupported);
    }
    let p = candidate.planes[0];
    let size = p.object_size.ok_or(Reject::MissingObjectSize)?;
    if p.row_pitch == 0 || p.offset >= size {
        return Err(Reject::InvalidPlaneLayout);
    }
    if candidate.modifier == DRM_FORMAT_MOD_LINEAR {
        let row = (w as u64)
            .checked_mul(candidate.format.bytes_per_pixel())
            .ok_or(Reject::Overflow)?;
        if p.row_pitch < row {
            return Err(Reject::InvalidPlaneLayout);
        }
        let end = p
            .row_pitch
            .checked_mul((h - 1) as u64)
            .and_then(|n| n.checked_add(p.offset))
            .and_then(|n| n.checked_add(row))
            .ok_or(Reject::Overflow)?;
        if end > size {
            return Err(Reject::InvalidPlaneLayout);
        }
    }
    // Tiled/compressed layouts cannot be interpreted as width*4 rows. Actual
    // modifier import and explicit plane layouts are validated by the driver.
    Ok(ImportPlan {
        frame: candidate.frame,
        format: candidate.format,
        modifier: candidate.modifier,
        extent: candidate.extent,
        plane_offset: p.offset,
        row_pitch: p.row_pitch,
        object_size: size,
        dedicated_only: support.dedicated_only,
    })
}

/// Private scratch resource lifecycle. Each transition reports evidence from
/// the actual backend (not merely command submission on the Rust side).
/// One slot only; instantiate a small pool and drop if none is free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScratchState {
    Free,
    CopyQueued,
    CopySubmitted,
    FenceExported,
    ReadInFlight,
    Retired,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseError {
    Busy,
    StaleFrame,
    WrongState,
    Retiring,
}
#[derive(Debug)]
pub struct ScratchLease {
    target_epoch: u64,
    geometry_epoch: u64,
    state: ScratchState,
    active: Option<FrameId>,
    last_sequence: Option<u64>,
    retire_requested: bool,
}
impl ScratchLease {
    pub fn new(target_epoch: u64, geometry_epoch: u64) -> Self {
        Self {
            target_epoch,
            geometry_epoch,
            state: ScratchState::Free,
            active: None,
            last_sequence: None,
            retire_requested: false,
        }
    }
    pub fn state(&self) -> ScratchState {
        self.state
    }
    pub fn active_frame(&self) -> Option<FrameId> {
        self.active
    }
    pub fn begin_copy(&mut self, frame: FrameId) -> Result<(), LeaseError> {
        if self.retire_requested {
            return Err(LeaseError::Retiring);
        }
        if frame.target_epoch != self.target_epoch
            || frame.geometry_epoch != self.geometry_epoch
            || self.last_sequence.is_some_and(|s| frame.sequence <= s)
        {
            return Err(LeaseError::StaleFrame);
        }
        if self.state != ScratchState::Free {
            return Err(LeaseError::Busy);
        }
        self.active = Some(frame);
        self.last_sequence = Some(frame.sequence);
        self.state = ScratchState::CopyQueued;
        Ok(())
    }
    fn advance(
        &mut self,
        frame: FrameId,
        old: ScratchState,
        new: ScratchState,
    ) -> Result<(), LeaseError> {
        if self.active != Some(frame) {
            return Err(LeaseError::StaleFrame);
        }
        if self.retire_requested {
            return Err(LeaseError::Retiring);
        }
        if self.state != old {
            return Err(LeaseError::WrongState);
        }
        self.state = new;
        Ok(())
    }
    /// DRI3/X server evidence the copy reached driver implicit submission,
    /// not GPU completion. An X11 flush/round-trip alone is not general proof.
    pub fn producer_submitted(&mut self, frame: FrameId) -> Result<(), LeaseError> {
        self.advance(frame, ScratchState::CopyQueued, ScratchState::CopySubmitted)
    }
    /// READ sync_file snapshot exported from this *private* buffer.
    /// Nothing may schedule another writer before release.
    pub fn acquire_fence_exported(&mut self, frame: FrameId) -> Result<(), LeaseError> {
        self.advance(
            frame,
            ScratchState::CopySubmitted,
            ScratchState::FenceExported,
        )
    }
    /// Actual Vulkan submit with imported semaphore and ownership acquire.
    pub fn gpu_read_submitted(&mut self, frame: FrameId) -> Result<(), LeaseError> {
        self.advance(
            frame,
            ScratchState::FenceExported,
            ScratchState::ReadInFlight,
        )
    }
    fn free_or_retire(&mut self) {
        self.active = None;
        self.state = if self.retire_requested {
            ScratchState::Retired
        } else {
            ScratchState::Free
        };
    }
    /// GPU completion *and external queue ownership released* are proven.
    /// Caller can now reuse or retire. A timeout is not completion.
    pub fn gpu_read_completed_and_released(&mut self, frame: FrameId) -> Result<(), LeaseError> {
        if self.active != Some(frame) {
            return Err(LeaseError::StaleFrame);
        }
        if self.state != ScratchState::ReadInFlight {
            return Err(LeaseError::WrongState);
        }
        self.free_or_retire();
        Ok(())
    }
    /// Cancellation before Vulkan submission. Caller must first prove X server
    /// no longer accesses this scratch slot. Do not call after read submitted.
    pub fn abandoned_after_producer_idle(&mut self, frame: FrameId) -> Result<(), LeaseError> {
        if self.active != Some(frame) {
            return Err(LeaseError::StaleFrame);
        }
        if !matches!(
            self.state,
            ScratchState::CopyQueued | ScratchState::CopySubmitted | ScratchState::FenceExported
        ) {
            return Err(LeaseError::WrongState);
        }
        self.free_or_retire();
        Ok(())
    }
    /// Stop, focus change, resize/source replacement: no new leases or
    /// presentation, but keep in-flight resources until real completion.
    pub fn retire(&mut self) {
        self.retire_requested = true;
        if self.state == ScratchState::Free {
            self.state = ScratchState::Retired;
        }
    }
}

/// Retain original DMA-BUF FD for per-lease sync ioctls; Vulkan import uses
/// an independently duplicated fd. On any failure/drop, duplicate is closed.
pub struct RetainedDmaBuf(OwnedFd);
impl RetainedDmaBuf {
    pub fn new(fd: OwnedFd) -> Self {
        Self(fd)
    }
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
    pub fn duplicate_for_import(&self) -> io::Result<ImportFd> {
        self.0.try_clone().map(ImportFd)
    }
}

/// Owns the not-yet-consumed fd. A failed Vulkan import leaves ownership
/// with this object, so ordinary drop closes it.
pub struct ImportFd(OwnedFd);
impl ImportFd {
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
    /// Relinquish this fd only when the Vulkan import operation succeeded.
    ///
    /// # Safety
    /// An external API has already accepted ownership of this exact fd
    /// (not a different duplicate). Calling on failure leaks it; the caller
    /// must never close or reuse it after successful import.
    pub unsafe fn imported_successfully(self) {
        let _ = self.0.into_raw_fd();
    }
}

/// A Linux SYNC_FD may be -1 to denote an already signaled semaphore;
/// never manufacture OwnedFd(-1). Actual fd uses same success-transfer rule.
pub enum SyncFile {
    AlreadySignaled,
    Fd(ImportFd),
}
impl SyncFile {
    pub fn raw_for_import(&self) -> RawFd {
        match self {
            Self::AlreadySignaled => -1,
            Self::Fd(fd) => fd.as_fd().as_raw_fd(),
        }
    }
    /// # Safety
    /// Vulkan successfully imported the payload; for an actual fd, ownership
    /// of that exact fd passed to Vulkan.
    pub unsafe fn imported_successfully(self) {
        if let Self::Fd(fd) = self {
            unsafe {
                fd.imported_successfully();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::fd::FromRawFd, os::unix::net::UnixStream};
    pub(super) fn fixture() -> (Target, Candidate, Capabilities) {
        let node = DrmNode {
            major: 226,
            minor: 128,
        };
        let frame = FrameId {
            target_epoch: 1,
            geometry_epoch: 2,
            sequence: 3,
        };
        let target = Target {
            target_epoch: 1,
            geometry_epoch: 2,
            extent: (2560, 1440),
            source: Source::PrivateX11Copy,
        };
        let candidate = Candidate {
            frame,
            source: target.source,
            synchronization: Synchronization::PrivateImplicitBridge,
            extent: target.extent,
            source_render_node: Some(node),
            format: Format::Xrgb8888,
            modifier: DRM_FORMAT_MOD_LINEAR,
            planes: vec![Plane {
                offset: 64,
                row_pitch: 10240,
                object_size: Some(64 + 10240 * 1440),
            }],
        };
        let caps = Capabilities {
            render_node: Some(node),
            external_dma_buf: true,
            external_memory_fd: true,
            drm_format_modifier: true,
            foreign_queue_ownership: true,
            semaphore_sync_fd: true,
            portal_timeline_bridge: true,
            modifiers: vec![ModifierCapability {
                format: Format::Xrgb8888,
                modifier: DRM_FORMAT_MOD_LINEAR,
                memory_planes: 1,
                sampled_image: true,
                dma_buf_importable: true,
                dedicated_only: true,
            }],
        };
        (target, candidate, caps)
    }
    #[test]
    fn visual_masks_and_alpha_not_assumed() {
        let v = X11Visual {
            depth: 24,
            bits_per_pixel: 32,
            lsb_first: true,
            red_mask: 0xff0000,
            green_mask: 0xff00,
            blue_mask: 0xff,
        };
        assert_eq!(v.format().unwrap().fourcc(), u32::from_le_bytes(*b"XR24"));
        assert_eq!(X11Visual { depth: 32, ..v }.format(), Err(Reject::Format));
        assert_eq!(
            X11Visual {
                red_mask: 0xff,
                ..v
            }
            .format(),
            Err(Reject::Format)
        );
        assert_eq!(
            X11Visual {
                lsb_first: false,
                ..v
            }
            .format(),
            Err(Reject::Format)
        );
    }
    #[test]
    fn linear_geometry_pitch_offset_and_size() {
        let (t, mut c, d) = fixture();
        assert!(validate(t, &c, &d).unwrap().dedicated_only);
        c.planes[0].row_pitch = 10239;
        assert_eq!(validate(t, &c, &d), Err(Reject::InvalidPlaneLayout));
        c.planes[0].row_pitch = 10240;
        c.planes[0].object_size = Some(10240 * 1440);
        assert_eq!(validate(t, &c, &d), Err(Reject::InvalidPlaneLayout));
        c.planes[0].object_size = None;
        assert_eq!(validate(t, &c, &d), Err(Reject::MissingObjectSize));
        c.planes[0].object_size = Some(u64::MAX);
        c.planes[0].row_pitch = u64::MAX;
        assert_eq!(validate(t, &c, &d), Err(Reject::Overflow));
    }
    #[test]
    fn modifier_and_plane_count_must_match_exactly() {
        let (t, mut c, mut d) = fixture();
        c.modifier = DRM_FORMAT_MOD_INVALID;
        assert_eq!(validate(t, &c, &d), Err(Reject::UnknownModifier));
        c.modifier = 0x0200_0000_0000_0001;
        assert_eq!(validate(t, &c, &d), Err(Reject::ModifierUnsupported));
        d.modifiers[0].modifier = c.modifier;
        c.planes[0].row_pitch = 128; // compressed modifier: no linear width*4 guess
        assert!(validate(t, &c, &d).is_ok());
        d.modifiers[0].memory_planes = 2;
        assert_eq!(validate(t, &c, &d), Err(Reject::PlaneCount));
        d.modifiers[0].memory_planes = 1;
        d.modifiers[0].dma_buf_importable = false;
        assert_eq!(validate(t, &c, &d), Err(Reject::ModifierUnsupported));
    }
    #[test]
    fn fail_closed_identity_source_and_synchronization() {
        let (t, mut c, mut d) = fixture();
        c.source = Source::DirectForeignPixmap;
        assert_eq!(validate(t, &c, &d), Err(Reject::UncoordinatedSource));
        c.source = t.source;
        c.synchronization = Synchronization::Missing;
        assert_eq!(validate(t, &c, &d), Err(Reject::MissingSynchronization));
        c.synchronization = Synchronization::PrivateImplicitBridge;
        d.render_node = None;
        assert_eq!(validate(t, &c, &d), Err(Reject::MissingDeviceIdentity));
        d.render_node = Some(DrmNode {
            major: 226,
            minor: 129,
        });
        assert_eq!(validate(t, &c, &d), Err(Reject::DeviceMismatch));
        d.render_node = c.source_render_node;
        c.frame.geometry_epoch += 1;
        assert_eq!(validate(t, &c, &d), Err(Reject::StaleEpoch));
    }
    #[test]
    fn portal_timeline_required_for_candidate() {
        let (mut t, mut c, mut d) = fixture();
        t.source = Source::AuthorizedPortalLease;
        c.source = t.source;
        assert_eq!(validate(t, &c, &d), Err(Reject::MissingSynchronization));
        c.synchronization = Synchronization::PortalTimeline;
        d.portal_timeline_bridge = false;
        assert_eq!(validate(t, &c, &d), Err(Reject::MissingCapability));
        d.portal_timeline_bridge = true;
        assert!(validate(t, &c, &d).is_ok());
    }
    #[test]
    fn scratch_reuse_requires_read_completion_and_correct_sequence() {
        let (_, c, _) = fixture();
        let frame = c.frame;
        let mut slot = ScratchLease::new(frame.target_epoch, frame.geometry_epoch);
        let next = FrameId {
            sequence: frame.sequence + 1,
            ..frame
        };
        slot.begin_copy(frame).unwrap();
        assert_eq!(slot.begin_copy(next), Err(LeaseError::Busy));
        assert_eq!(slot.gpu_read_submitted(frame), Err(LeaseError::WrongState));
        slot.producer_submitted(frame).unwrap();
        slot.acquire_fence_exported(frame).unwrap();
        slot.gpu_read_submitted(frame).unwrap();
        assert_eq!(
            slot.abandoned_after_producer_idle(frame),
            Err(LeaseError::WrongState)
        );
        assert_eq!(
            slot.gpu_read_completed_and_released(next),
            Err(LeaseError::StaleFrame)
        );
        slot.gpu_read_completed_and_released(frame).unwrap();
        assert_eq!(slot.begin_copy(frame), Err(LeaseError::StaleFrame));
        slot.begin_copy(next).unwrap();
    }
    #[test]
    fn retiring_keeps_inflight_resources_and_rejects_stale_submissions() {
        let (_, c, _) = fixture();
        let frame = c.frame;
        let mut slot = ScratchLease::new(frame.target_epoch, frame.geometry_epoch);
        slot.begin_copy(frame).unwrap();
        slot.producer_submitted(frame).unwrap();
        slot.acquire_fence_exported(frame).unwrap();
        slot.retire();
        assert_eq!(slot.gpu_read_submitted(frame), Err(LeaseError::Retiring));
        assert_eq!(slot.state(), ScratchState::FenceExported);
        slot.abandoned_after_producer_idle(frame).unwrap();
        assert_eq!(slot.state(), ScratchState::Retired);
        let mut second = ScratchLease::new(frame.target_epoch, frame.geometry_epoch);
        second.begin_copy(frame).unwrap();
        second.producer_submitted(frame).unwrap();
        second.acquire_fence_exported(frame).unwrap();
        second.gpu_read_submitted(frame).unwrap();
        second.retire();
        assert_eq!(second.state(), ScratchState::ReadInFlight);
        second.gpu_read_completed_and_released(frame).unwrap();
        assert_eq!(second.state(), ScratchState::Retired);
    }
    #[test]
    fn fd_failure_drop_and_success_transfer() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let retained = RetainedDmaBuf::new(a.into());
        let failed = retained.duplicate_for_import().unwrap();
        assert_ne!(retained.as_fd().as_raw_fd(), failed.as_fd().as_raw_fd());
        drop(failed);
        let imported = retained.duplicate_for_import().unwrap();
        let raw = imported.as_fd().as_raw_fd();
        // Simulate Vulkan owning the fd after a successful call: relinquish
        // locally, then hold/drop that sole ownership in a mock external API.
        unsafe {
            imported.imported_successfully();
        }
        let mock_vulkan = unsafe { OwnedFd::from_raw_fd(raw) };
        drop(retained);
        drop(mock_vulkan);
        let mut one = [0];
        assert_eq!(b.read(&mut one).unwrap(), 0);
        let signaled = SyncFile::AlreadySignaled;
        assert_eq!(signaled.raw_for_import(), -1);
        unsafe {
            signaled.imported_successfully();
        }
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::preflight::*;
    use super::*;

    #[test]
    fn matrix_blocks_unverified_paths() {
        let (mut t, mut c, mut caps) = super::tests::fixture();
        t.extent = (7680, 4320);
        c.extent = t.extent;
        let size = 132_710_400;
        c.planes[0] = Plane {
            offset: 0,
            row_pitch: 30720,
            object_size: Some(size),
        };
        let v = X11Visual {
            depth: 24,
            bits_per_pixel: 32,
            lsb_first: true,
            red_mask: 0xff0000,
            green_mask: 0xff00,
            blue_mask: 0xff,
        };
        let limits = Limits {
            max_extent: t.extent,
            slots: 2,
            other_bytes: 64,
            available_bytes: size * 2 + 64,
        };
        let e = Evidence {
            frame: Some(c.frame),
            fourcc: c.format.fourcc(),
            bgra_unorm_force_opaque: true,
            queried_modifier: Some(0),
            driver_layout_matches: true,
            pitch_alignment: 4,
            plane_alignment: 4,
            image_memory_bits: 3,
            fd_memory_bits: 2,
            required_bytes: size,
            dedicated_binding: true,
            producer_submitted: true,
            temporary_sync_fd_import: true,
            foreign_acquire_preserves_contents: true,
            release_before_reuse: true,
            resident_sample_to_present: true,
        };
        let check = |c: &Candidate, caps: &Capabilities, e| assess(t, c, caps, v, limits, e);
        assert_eq!(check(&c, &caps, e).unwrap().compatible_types, 2);
        assert_eq!(validate(t, &c, &caps), Err(Reject::Geometry));
        for (bad, reason) in [
            (Evidence { frame: None, ..e }, Block::StaleEvidence),
            (Evidence { fourcc: 0, ..e }, Block::Format),
            (
                Evidence {
                    queried_modifier: None,
                    ..e
                },
                Block::Modifier,
            ),
            (
                Evidence {
                    pitch_alignment: 0,
                    ..e
                },
                Block::Layout,
            ),
            (
                Evidence {
                    fd_memory_bits: 4,
                    ..e
                },
                Block::MemoryType,
            ),
            (
                Evidence {
                    dedicated_binding: false,
                    ..e
                },
                Block::Binding,
            ),
            (
                Evidence {
                    producer_submitted: false,
                    ..e
                },
                Block::Sync,
            ),
            (
                Evidence {
                    temporary_sync_fd_import: false,
                    ..e
                },
                Block::Sync,
            ),
            (
                Evidence {
                    foreign_acquire_preserves_contents: false,
                    ..e
                },
                Block::Sync,
            ),
            (
                Evidence {
                    release_before_reuse: false,
                    ..e
                },
                Block::Sync,
            ),
            (
                Evidence {
                    resident_sample_to_present: false,
                    ..e
                },
                Block::ReadbackRequiredOrUnknown,
            ),
        ] {
            assert_eq!(check(&c, &caps, bad), Err(reason));
        }
        c.planes[0].row_pitch -= 1;
        assert_eq!(
            check(&c, &caps, e),
            Err(Block::Metadata(Reject::InvalidPlaneLayout))
        );
        c.planes[0].row_pitch += 1;
        caps.modifiers.push(caps.modifiers[0]);
        assert_eq!(check(&c, &caps, e), Err(Block::Modifier));
    }

    #[test]
    fn checked_pool_and_ownership() {
        let l = Limits {
            max_extent: (3840, 2160),
            slots: 3,
            other_bytes: 1,
            available_bytes: 99_532_801,
        };
        assert_eq!(pool_bytes(33_177_600, l), Ok(l.available_bytes));
        assert_eq!(
            pool_bytes(
                33_177_600,
                Limits {
                    available_bytes: l.available_bytes - 1,
                    ..l
                }
            ),
            Err(Block::Budget {
                required: l.available_bytes
            })
        );
        assert_eq!(pool_bytes(u64::MAX, l), Err(Block::Overflow));
        assert_eq!(pool_bytes(1, Limits { slots: 1, ..l }), Err(Block::Slots));
        for success in [true, false] {
            assert_eq!(
                disposition(Payload::RetainedOriginal, success),
                Disposition::RejectOriginal
            );
            assert_eq!(
                disposition(Payload::SignaledMinusOne, success),
                Disposition::NoDescriptor
            );
            for p in [Payload::MemoryDuplicate, Payload::AcquireSyncFile] {
                assert_eq!(
                    disposition(p, success),
                    if success {
                        Disposition::ConsumedByDriver
                    } else {
                        Disposition::DropLocally
                    }
                );
            }
        }
    }
}
