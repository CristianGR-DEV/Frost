//! DRI3 private-copy planning only. No driver calls, FD operations or automatic
//! CPU readback. Even a complete matrix permits only an isolated hardware probe.
use super::{
    validate_extent, Candidate, Capabilities, FrameId, ImportPlan, Reject, Source, Target,
    X11Visual, DRM_FORMAT_MOD_LINEAR,
};

/// Evidence must refer to the same image, lease, device and queue. Never reuse
/// an observation across epochs. Unknown booleans are false.
#[derive(Clone, Copy, Debug, Default)]
pub struct Evidence {
    pub frame: Option<FrameId>,
    pub fourcc: u32,
    pub bgra_unorm_force_opaque: bool,
    pub queried_modifier: Option<u64>,
    pub driver_layout_matches: bool,
    pub pitch_alignment: u64,
    pub plane_alignment: u64,
    pub image_memory_bits: u32,
    pub fd_memory_bits: u32,
    pub required_bytes: u64,
    pub dedicated_binding: bool,
    pub producer_submitted: bool,
    pub temporary_sync_fd_import: bool,
    pub foreign_acquire_preserves_contents: bool,
    pub release_before_reuse: bool,
    pub resident_sample_to_present: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Actual selected output, backend and image-format query limits combined.
    pub max_extent: (u32, u32),
    pub slots: u8,
    /// Other concurrently live allocations, including old pools and presentation.
    pub other_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    Metadata(Reject),
    NotPrivateX11,
    StaleEvidence,
    Format,
    Modifier,
    Layout,
    MemoryType,
    Binding,
    Sync,
    ReadbackRequiredOrUnknown,
    Slots,
    Overflow,
    Budget { required: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProbeOnly {
    pub metadata: ImportPlan,
    pub compatible_types: u32,
    pub required_bytes: u64,
}

/// Assumes identical per-slot allocation sizes. For heterogeneous slots use
/// their largest actual size. Charge imported memory once, not once per FD.
pub fn pool_bytes(object_size: u64, limits: Limits) -> Result<u64, Block> {
    if !(2..=3).contains(&limits.slots) {
        return Err(Block::Slots);
    }
    if object_size == 0 {
        return Err(Block::Binding);
    }
    let required = object_size
        .checked_mul(u64::from(limits.slots))
        .and_then(|n| n.checked_add(limits.other_bytes))
        .ok_or(Block::Overflow)?;
    if required > limits.available_bytes {
        return Err(Block::Budget { required });
    }
    Ok(required)
}

/// Caller must intersect limits with actual available heap headroom. Unknown
/// size, alignment, sync or resident presentation path blocks the proposal.
pub fn assess(
    target: Target,
    candidate: &Candidate,
    caps: &Capabilities,
    visual: X11Visual,
    limits: Limits,
    e: Evidence,
) -> Result<ProbeOnly, Block> {
    if candidate.source != Source::PrivateX11Copy {
        return Err(Block::NotPrivateX11);
    }
    let max = (
        limits.max_extent.0.min(u32::from(u16::MAX)),
        limits.max_extent.1.min(u32::from(u16::MAX)),
    );
    let m = validate_extent(target, candidate, caps, max).map_err(Block::Metadata)?;
    if e.frame != Some(m.frame) {
        return Err(Block::StaleEvidence);
    }
    if visual.format() != Ok(m.format)
        || e.fourcc != m.format.fourcc()
        || !e.bgra_unorm_force_opaque
        || !cfg!(target_endian = "little")
    {
        return Err(Block::Format);
    }
    if e.queried_modifier != Some(m.modifier)
        || caps
            .modifiers
            .iter()
            .filter(|c| c.modifier == m.modifier && c.format == m.format)
            .count()
            != 1
    {
        return Err(Block::Modifier);
    }
    let aligned = |v: u64, a: u64| a != 0 && v.checked_rem(a) == Some(0);
    if !e.driver_layout_matches
        || !aligned(m.row_pitch, e.pitch_alignment)
        || !aligned(m.plane_offset, e.plane_alignment)
        || m.row_pitch > u64::from(u32::MAX)
        || m.plane_offset > u64::from(u32::MAX)
        || (m.modifier == DRM_FORMAT_MOD_LINEAR
            && (!aligned(m.row_pitch, 4) || !aligned(m.plane_offset, 4)))
    {
        return Err(Block::Layout);
    }
    let compatible_types = e.image_memory_bits & e.fd_memory_bits;
    if compatible_types == 0 {
        return Err(Block::MemoryType);
    }
    // Binding offset zero. Plane offset is already part of the image layout.
    if e.required_bytes == 0
        || e.required_bytes > m.object_size
        || (m.dedicated_only && !e.dedicated_binding)
    {
        return Err(Block::Binding);
    }
    if !(e.producer_submitted
        && e.temporary_sync_fd_import
        && e.foreign_acquire_preserves_contents
        && e.release_before_reuse)
    {
        return Err(Block::Sync);
    }
    if !e.resident_sample_to_present {
        return Err(Block::ReadbackRequiredOrUnknown);
    }
    Ok(ProbeOnly {
        metadata: m,
        compatible_types,
        required_bytes: pool_bytes(m.object_size, limits)?,
    })
}

/// Offline ownership audit, never a substitute for OwnedFd. Apply separately
/// to the memory duplicate and each acquire sync_file. Never pass the retained
/// DMA-BUF original to an ownership-consuming import.
#[derive(Debug, PartialEq, Eq)]
pub enum Payload {
    RetainedOriginal,
    MemoryDuplicate,
    AcquireSyncFile,
    SignaledMinusOne,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Disposition {
    RejectOriginal,
    DropLocally,
    ConsumedByDriver,
    NoDescriptor,
}
pub fn disposition(payload: Payload, import_succeeded: bool) -> Disposition {
    match payload {
        Payload::RetainedOriginal => Disposition::RejectOriginal,
        Payload::SignaledMinusOne => Disposition::NoDescriptor,
        _ if import_succeeded => Disposition::ConsumedByDriver,
        _ => Disposition::DropLocally,
    }
}
