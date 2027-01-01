use crate::live_budget::{BusySample, LiveBudgetPolicy, LiveBudgetRequest};
use crate::{
    adapters::{self, Adapter, DeviceKey},
    capacity::{self, Grid},
};
use ash::{vk, Device, Entry, Instance};
use frost_render::Outcome;
use std::{fs, io::Cursor, sync::Arc};
mod reservation;
use reservation::Frames;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub const MAX_WIDTH: usize = 2560;
pub const MAX_HEIGHT: usize = 1440;
pub const MAX_SLOTS: usize = capacity::MAX_SLOTS as usize;
// 255*d*d + d*d/2 must fit a signed 32-bit integer in the shader.
pub const MAX_DENOMINATOR: u32 = capacity::MAX_FACTOR as u32;

fn reduce(mut a: u32, mut b: u32) -> (u32, u32) {
    let pair = (a, b);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    (pair.0 / a, pair.1 / a)
}

/// Convert a planner's integer nanosecond offset/span to a supported ratio.
/// Preserve representable values. Otherwise round to the nearest grid point,
/// rejecting endpoints. The caller must handle any collisions after rounding.
pub fn planner_fraction(offset_ns: u64, span_ns: u64) -> Result<(u32, u32)> {
    if offset_ns == 0 || offset_ns >= span_ns || span_ns > 1_000_000_000 {
        return Err("expected 0 < offset < span <= 1 second".into());
    }
    let exact = reduce(offset_ns as u32, span_ns as u32);
    if exact.1 <= MAX_DENOMINATOR {
        return Ok(exact);
    }
    let n = ((offset_ns * u64::from(MAX_DENOMINATOR) + span_ns / 2) / span_ns) as u32;
    if n == 0 || n >= MAX_DENOMINATOR {
        return Err("fraction rounds to an endpoint".into());
    }
    Ok(reduce(n, MAX_DENOMINATOR))
}

fn plan(fractions: &[(u32, u32)], r: u32) -> Result<([i32; 6], i32)> {
    if !(1..=MAX_SLOTS).contains(&fractions.len()) {
        return Err("expected 1..3 fractions".into());
    }
    let mut args = [0; 6];
    let mut halo = 0;
    let mut last = (0, 1);
    for (i, &(num, den)) in fractions.iter().enumerate() {
        if num == 0 || num >= den {
            return Err("fraction outside (0,1)".into());
        }
        let (n, d) = reduce(num, den);
        if d > MAX_DENOMINATOR {
            return Err("reduced denominator exceeds 2880".into());
        }
        if n * last.1 <= last.0 * d {
            return Err("fractions must be strictly increasing".into());
        }
        last = (n, d);
        halo = halo.max((r * n.max(d - n)).div_ceil(d));
        args[2 * i] = n as i32;
        args[2 * i + 1] = d as i32;
    }
    Ok((args, halo as i32))
}

/// Sample density per axis, independent of the output dimensions and cadence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowScale {
    Half,
    ThreeQuarters,
    #[default]
    Full,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowMode {
    Performance,
    #[default]
    Quality,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowOptions {
    pub scale: FlowScale,
    pub mode: FlowMode,
}
impl FlowOptions {
    /// Returns (samples per 16 pixels, search reach in native pixels).
    /// None selects the existing full-resolution path.
    pub fn grid(self, w: usize, h: usize, r: i32) -> Option<(i32, i32)> {
        if w < 16 || h < 16 || !(1..=3).contains(&r) || self == Self::default() {
            return None;
        }
        Some(match self.scale {
            FlowScale::Half => (8, r * 2),
            FlowScale::ThreeQuarters => (12, (r * 4 + 2) / 3),
            FlowScale::Full => (16, r),
        })
    }
}

/// Optional, conservative processing for captured content; disabled by default.
/// A protected pixel is a heuristic, not a semantic HUD/occlusion mask.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfidenceOptions {
    pub protect_ui: bool,
    pub avoid_ghosting: bool,
    pub skip_repeated: bool,
    pub skip_scene_change: bool,
    /// None retains the original exactly two-thirds reliable-pixel threshold.
    /// Some(1..=100) requires this percentage of reliable pixels per slot.
    pub minimum_reliable_percent: Option<u8>,
}
impl ConfidenceOptions {
    pub fn conservative() -> Self {
        Self {
            protect_ui: true,
            avoid_ghosting: true,
            skip_repeated: true,
            skip_scene_change: true,
            minimum_reliable_percent: Some(75),
        }
    }
    fn flags(self) -> i32 {
        i32::from(self.protect_ui) | (i32::from(self.avoid_ghosting) << 1)
    }
    fn validate(self) -> Result<()> {
        if self
            .minimum_reliable_percent
            .is_some_and(|p| !(1..=100).contains(&p))
        {
            return Err("minimum reliable percent must be 1..=100".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InterpolationOptions {
    pub flow: FlowOptions,
    pub confidence: ConfidenceOptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Deadline,
    Backlog,
    SourceRate,
    BudgetUnavailable,
    NoNetGain,
    LatencyBudget,
    Repeated,
    SceneChange,
    DeviceBusy,
    LowConfidence,
}
#[derive(Debug)]
pub struct ConfidenceSlot {
    pub outcome: Outcome,
    /// None if no dispatch occurred. Otherwise counts tags with reliable samples.
    pub reliable_pixels: Option<usize>,
    pub total_pixels: usize,
    pub skip_reason: Option<SkipReason>,
}
#[derive(Debug)]
pub struct ConfidenceBatch {
    pub slots: Vec<ConfidenceSlot>,
    /// Zero if skipped without dispatch. This measures GPU compute, not FPS.
    pub gpu_ms: f64,
}
impl ConfidenceBatch {
    fn skipped(slots: usize, total_pixels: usize, reason: SkipReason) -> Self {
        Self {
            slots: (0..slots)
                .map(|_| ConfidenceSlot {
                    outcome: Outcome::Skip,
                    reliable_pixels: None,
                    total_pixels,
                    skip_reason: Some(reason),
                })
                .collect(),
            gpu_ms: 0.0,
        }
    }
    fn into_legacy(self) -> (Vec<Outcome>, f64) {
        (
            self.slots.into_iter().map(|s| s.outcome).collect(),
            self.gpu_ms,
        )
    }
}

/// An application-defined session plus a generation that changes on seek,
/// cut/reset, capture-discontinuity or frame-ID namespace reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamKey {
    pub session: u64,
    pub epoch: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceStamp {
    pub id: u64,
    pub timestamp_ns: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct SourceFrame<'a> {
    pub stamp: SourceStamp,
    pub rgb: &'a [u8],
}
#[derive(Clone, Copy, Debug)]
pub struct SequentialPair<'a> {
    pub stream: StreamKey,
    pub size: (usize, usize),
    pub first: SourceFrame<'a>,
    pub second: SourceFrame<'a>,
    /// Clear reuse before this otherwise valid chronological pair.
    pub reset_before: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMiss {
    NoPriorPair,
    Reset,
    DifferentStream,
    DifferentGeometry,
    DifferentSource,
    ContentMismatch,
    UncachedMemory,
    NonSequential,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadStatus {
    NotUploaded,
    ReusedSource,
    UploadedBoth(CacheMiss),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadReport {
    pub status: UploadStatus,
    /// Source RGB8 bytes copied into coherent Vulkan storage (excluding padding).
    pub uploaded_bytes: usize,
    pub reused_bytes: usize,
    /// Bytes compared against the cached source to establish exact equality.
    /// This is the length checked, not necessarily every byte read on mismatch.
    pub compared_bytes: usize,
    /// True only when reuse was committed after fence and ALL slots generated.
    pub cache_committed: bool,
}
impl UploadReport {
    fn not_uploaded() -> Self {
        Self {
            status: UploadStatus::NotUploaded,
            uploaded_bytes: 0,
            reused_bytes: 0,
            compared_bytes: 0,
            cache_committed: false,
        }
    }
}
#[derive(Debug)]
pub struct SequentialBatch {
    pub batch: ConfidenceBatch,
    pub upload: UploadReport,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhysicalSlot {
    First,
    Second,
}
impl PhysicalSlot {
    fn offset(self, bytes: usize) -> usize {
        if self == Self::First {
            0
        } else {
            bytes
        }
    }
    fn other(self) -> Self {
        if self == Self::First {
            Self::Second
        } else {
            Self::First
        }
    }
}
#[derive(Clone, Copy, Debug)]
struct SequenceMeta {
    stream: StreamKey,
    first: SourceStamp,
    second: SourceStamp,
    reset_before: bool,
}
impl SequenceMeta {
    fn validate(self) -> Result<()> {
        if self.first.id >= self.second.id || self.first.timestamp_ns >= self.second.timestamp_ns {
            return Err("sequential pair requires strictly increasing IDs and timestamps".into());
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug)]
struct CachedSource {
    stream: StreamKey,
    size: (usize, usize),
    stamp: SourceStamp,
    slot: PhysicalSlot,
}
#[derive(Clone, Copy, Debug)]
struct UploadPlan {
    first: PhysicalSlot,
    second: PhysicalSlot,
    report: UploadReport,
}
impl UploadPlan {
    fn both(bytes: usize, reason: CacheMiss, compared: usize) -> Self {
        Self {
            first: PhysicalSlot::First,
            second: PhysicalSlot::Second,
            report: UploadReport {
                status: UploadStatus::UploadedBoth(reason),
                uploaded_bytes: bytes * 2,
                reused_bytes: 0,
                compared_bytes: compared,
                cache_committed: false,
            },
        }
    }
    fn reuse(slot: PhysicalSlot, first_rgb: &[u8], cached_rgb: &[u8]) -> Self {
        if first_rgb != cached_rgb {
            return Self::both(first_rgb.len(), CacheMiss::ContentMismatch, first_rgb.len());
        }
        Self {
            first: slot,
            second: slot.other(),
            report: UploadReport {
                status: UploadStatus::ReusedSource,
                uploaded_bytes: first_rgb.len(),
                reused_bytes: first_rgb.len(),
                compared_bytes: first_rgb.len(),
                cache_committed: false,
            },
        }
    }
}
fn candidate_source(
    cache: Option<CachedSource>,
    seq: Option<SequenceMeta>,
    size: (usize, usize),
    host_cached: bool,
) -> std::result::Result<PhysicalSlot, CacheMiss> {
    let seq = seq.ok_or(CacheMiss::NonSequential)?;
    if seq.reset_before {
        return Err(CacheMiss::Reset);
    }
    if !host_cached {
        return Err(CacheMiss::UncachedMemory);
    }
    let prior = cache.ok_or(CacheMiss::NoPriorPair)?;
    if prior.stream != seq.stream {
        return Err(CacheMiss::DifferentStream);
    }
    if prior.size != size {
        return Err(CacheMiss::DifferentGeometry);
    }
    if prior.stamp != seq.first {
        return Err(CacheMiss::DifferentSource);
    }
    Ok(prior.slot)
}
fn write_sources(dst: &mut [u8], a: &[u8], b: &[u8], plan: UploadPlan) {
    debug_assert_eq!(a.len(), b.len());
    let input_bytes = a.len() + b.len();
    debug_assert!(dst.len() >= input_bytes);
    // Clear only padding. Zeroing the last input word would clobber RGB8
    // bytes in the reused second physical slot at odd-pixel dimensions.
    dst[input_bytes..].fill(0);
    if plan.report.status != UploadStatus::ReusedSource {
        let i = plan.first.offset(a.len());
        dst[i..i + a.len()].copy_from_slice(a);
    }
    let i = plan.second.offset(a.len());
    dst[i..i + b.len()].copy_from_slice(b);
}
fn commit_source(
    sequence: Option<SequenceMeta>,
    size: (usize, usize),
    slot: PhysicalSlot,
    host_cached: bool,
    all_generated: bool,
) -> Option<CachedSource> {
    if !host_cached || !all_generated {
        return None;
    }
    let seq = sequence?;
    Some(CachedSource {
        stream: seq.stream,
        size,
        stamp: seq.second,
        slot,
    })
}

struct BudgetRun<'a> {
    policy: &'a mut LiveBudgetPolicy,
    request: LiveBudgetRequest,
}
struct PairInput<'a> {
    a: &'a [u8],
    b: &'a [u8],
    size: (usize, usize),
    sequence: Option<SequenceMeta>,
}

/// Strong scene-change heuristic over a deterministic grid of at most
/// 32x32 RGB samples. Both very different marginal color distributions and
/// major direct pixel differences must hold. It deliberately skips some
/// extreme fades/exposure changes, and cannot detect same-palette cuts.
pub(crate) fn strong_scene_change(a: &[u8], b: &[u8], w: usize, h: usize) -> bool {
    let (nx, ny) = (w.min(32), h.min(32));
    let mut histogram_a = [[0usize; 8]; 3];
    let mut histogram_b = [[0usize; 8]; 3];
    let mut different = 0usize;
    for gy in 0..ny {
        for gx in 0..nx {
            let x = (2 * gx + 1) * w / (2 * nx);
            let y = (2 * gy + 1) * h / (2 * ny);
            let i = 3 * (y * w + x);
            let mut large = false;
            for c in 0..3 {
                let (p, q) = (a[i + c], b[i + c]);
                histogram_a[c][p as usize / 32] += 1;
                histogram_b[c][q as usize / 32] += 1;
                large |= p.abs_diff(q) >= 80;
            }
            different += usize::from(large);
        }
    }
    let count = nx * ny;
    let overlap = histogram_a
        .iter()
        .flatten()
        .zip(histogram_b.iter().flatten())
        .map(|(&a, &b)| a.min(b))
        .sum::<usize>();
    // At least 70% very different positions and <45% overlapping color mass.
    different * 10 >= count * 7 && overlap * 100 < 3 * count * 45
}

const CAPACITY: usize = MAX_WIDTH * MAX_HEIGHT;
const GUARD: usize = capacity::GUARD_WORDS as usize;
// RGB8 inputs share the final input word when the frame length is odd.
const fn output_start(n: usize) -> usize {
    (6 * n).div_ceil(4)
}
const BYTES: u64 = ((output_start(CAPACITY) + MAX_SLOTS * CAPACITY + GUARD) * 4) as u64;
const STAGE: vk::ShaderStageFlags = vk::ShaderStageFlags::COMPUTE;

pub fn validate(a: &[u8], b: &[u8], w: usize, h: usize, r: i32) -> Result<()> {
    if w == 0 || h == 0 || w > MAX_WIDTH || h > MAX_HEIGHT {
        return Err("demo dimensions exceed 2560x1440".into());
    }
    validate_inputs(a, b, w, h, r)
}

fn validate_inputs(a: &[u8], b: &[u8], w: usize, h: usize, r: i32) -> Result<()> {
    let area = w.checked_mul(h).ok_or(capacity::Rejection::Overflow)?;
    let len = area.checked_mul(3).ok_or(capacity::Rejection::Overflow)?;
    if area == 0 {
        return Err(capacity::Rejection::EmptyExtent.into());
    }
    if !(0..=frost_render::MAX_RADIUS).contains(&r) {
        return Err("invalid radius".into());
    }
    if area > 512 && r > 3 {
        return Err("large fixture radius exceeds 3".into());
    }
    if a.len() != len || b.len() != a.len() {
        return Err("invalid RGB8 length".into());
    }
    Ok(())
}

/// Optional backend for systems without a per-device DRM load counter.
/// Report 0..=100 for this exact device or an error if unavailable.
pub type LoadMonitor = fn(DeviceKey) -> std::io::Result<u32>;

fn load(key: DeviceKey, path: Option<&str>, monitor: Option<LoadMonitor>) -> Result<u32> {
    let value = match monitor {
        Some(read) => read(key)?,
        None => fs::read_to_string(path.ok_or("GPU load monitor unavailable")?)?
            .trim()
            .parse::<u32>()?,
    };
    if value > 100 {
        return Err("GPU load reading outside 0..=100".into());
    }
    Ok(value)
}

/// Optional DRM counter only. Absence or a genuinely unsupported/denied read
/// is explicit; malformed/out-of-range data or other I/O errors are NOT
/// optional and cannot be reclassified as idle or missing.
fn optional_drm_load(
    path: Option<&str>,
    read: impl FnOnce(&str) -> std::io::Result<String>,
) -> Result<BusySample> {
    let Some(path) = path else {
        return Ok(BusySample::Unavailable);
    };
    let raw = match read(path) {
        Ok(raw) => raw,
        Err(e) if matches!(
            e.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::Unsupported
        ) => return Ok(BusySample::Unavailable),
        Err(e) => return Err(e.into()),
    };
    let value = raw.trim().parse::<u32>()?;
    if value > 100 {
        return Err("GPU load reading outside 0..=100".into());
    }
    Ok(BusySample::Measured(value))
}

#[test]
fn optional_drm_load_only_accepts_typed_absence() {
    use std::io::ErrorKind::{NotFound, PermissionDenied, Unsupported, InvalidData, Other};
    assert_eq!(optional_drm_load(None, |_| panic!("no path")).unwrap(), BusySample::Unavailable);
    for kind in [NotFound, PermissionDenied, Unsupported] {
        assert_eq!(optional_drm_load(Some("device"), |_| Err(kind.into())).unwrap(), BusySample::Unavailable);
    }
    for kind in [InvalidData, Other] {
        assert!(optional_drm_load(Some("device"), |_| Err(kind.into())).is_err());
    }
    for raw in ["", "busy", "101", "-1"] {
        assert!(optional_drm_load(Some("device"), |_| Ok(raw.into())).is_err());
    }
    for value in [0, 100] {
        assert_eq!(optional_drm_load(Some("device"), |_| Ok(format!("{value}\n"))).unwrap(), BusySample::Measured(value));
    }
}

#[test]
fn unavailable_counter_is_never_idle() {
    let key = DeviceKey { device_uuid: [1; 16], driver_uuid: [2; 16] };
    assert!(load(key, None, None).is_err());
    assert!(load(key, None, Some(|_| Err(std::io::ErrorKind::NotFound.into()))).is_err());
    assert!(load(key, None, Some(|_| Ok(101))).is_err());
    assert_eq!(load(key, None, Some(|k| Ok(k.driver_uuid[0] as u32))).unwrap(), 2);
    assert_eq!(load(key, None, Some(|_| Ok(0))).unwrap(), 0);
}

// NVML is opt-in. Keep caller-provided monitors authoritative.
fn nvml_enabled() -> bool {
    std::env::var_os("FROST_NVML").as_deref() == Some(std::ffi::OsStr::new("1"))
}

fn device_monitor(info: &Adapter, monitor: Option<LoadMonitor>) -> Result<Option<crate::nvml::Monitor>> {
    if monitor.is_none() && nvml_enabled() {
        if let Some(pci) = info.nvidia_pci {
            return Ok(Some(crate::nvml::Monitor::start(info.key, pci)?));
        }
    }
    load(info.key, info.load_path.as_deref(), monitor)?;
    Ok(None)
}

/// Only the explicitly bounded no-counter opening may accept absent DRM
/// telemetry. Caller-supplied monitors and explicitly selected NVML remain
/// authoritative; their failure is never downgraded.
fn device_monitor_for_opening(
    info: &Adapter,
    monitor: Option<LoadMonitor>,
    opening: Opening,
) -> Result<Option<crate::nvml::Monitor>> {
    if opening.allows_unavailable_counter()
        && monitor.is_none()
        && !(nvml_enabled() && info.nvidia_pci.is_some())
    {
        optional_drm_load(info.load_path.as_deref(), |path| fs::read_to_string(path))?;
        Ok(None)
    } else {
        device_monitor(info, monitor)
    }
}

/// Check the fixed demo buffer and sample the device counter, without creating a logical device.
pub fn preflight(info: &Adapter) -> Result<()> {
    info.capacity(MAX_WIDTH as u32, MAX_HEIGHT as u32, MAX_SLOTS as u32, Grid::Native8)?;
    device_monitor(info, None)?;
    Ok(())
}


// Own the dynamically loaded entry until the instance (and all logical
// devices retaining this owner) are destroyed. A function pointer must
// never outlive the loader library that supplied it.
struct InstanceOwner {
    instance: Instance,
    _entry: Entry,
}
impl Drop for InstanceOwner {
    fn drop(&mut self) {
        unsafe { self.instance.destroy_instance(None) }
    }
}
fn with_instance<T>(f: impl FnOnce(Arc<InstanceOwner>) -> Result<T>) -> Result<T> {
    // SAFETY: ash owns the loaded library; ownership transfers to the
    // InstanceOwner on success. A missing loader is an ordinary error.
    let entry = unsafe { Entry::load() }
        .map_err(|reason| format!("Vulkan loader unavailable: {reason}"))?;
    let version = unsafe { entry.try_enumerate_instance_version() }?
        .unwrap_or(vk::API_VERSION_1_0);
    if version < vk::API_VERSION_1_2 {
        return Err(format!("Vulkan loader API 1.2 required (reported version {version:#x})").into());
    }
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
    unsafe {
        let instance = entry.create_instance(
            &vk::InstanceCreateInfo::default().application_info(&app),
            None,
        )?;
        f(Arc::new(InstanceOwner { instance, _entry: entry }))
    }
}

/// Compatible devices and diagnostics. Does not allocate a frame buffer.
pub fn adapters() -> Result<(Vec<Adapter>, Vec<String>)> {
    with_instance(|instance| {
        let (found, rejected) = unsafe { adapters::discover(&instance.instance) }?;
        Ok((
            found.into_iter().map(|candidate| candidate.info).collect(),
            rejected,
        ))
    })
}

pub fn run(test: impl FnOnce(&mut Gpu) -> Result<()>) -> Result<()> {
    match std::env::var_os("FROST_OPTICAL_KEY") {
        Some(pin) => run_on(pin.to_str().ok_or("invalid FROST_OPTICAL_KEY")?.parse()?, None, test),
        None if nvml_enabled() => Err("FROST_NVML requires explicit FROST_OPTICAL_KEY".into()),
        None => open(Opening::Legacy(None), None, test),
    }
}

/// Pin one device/driver pair. Never substitute another adapter, even
/// when allocation, monitoring or queue creation fails.
pub fn run_on(
    key: DeviceKey,
    monitor: Option<LoadMonitor>,
    test: impl FnOnce(&mut Gpu) -> Result<()>,
) -> Result<()> {
    open(Opening::Legacy(Some(key)), monitor, test)
}

/// Open the exact device/driver pair without allocating frame storage.
/// Requires VK_EXT_memory_budget. Call Gpu::ensure_capacity before rendering,
/// including for small frames, and again on extent changes or slot growth.
/// A failed open never falls back to another device or allocation policy.
pub fn run_on_deferred(
    key: DeviceKey,
    monitor: Option<LoadMonitor>,
    test: impl FnOnce(&mut Gpu) -> Result<()>,
) -> Result<()> {
    open(Opening::Deferred(key), monitor, test)
}

/// Conservative precise reservation, including hardware with no optional
/// memory-budget extension. Requires explicit adapter identity and preparation.
/// Does not change the existing device load-monitor admission policy. Frame
/// storage (including coexistence during growth) never exceeds the old fixed
/// buffer's logical byte ceiling; the real driver allocation can be smaller
/// than that ceiling or fail normally.
pub fn run_on_bounded_deferred(
    key: DeviceKey,
    monitor: Option<LoadMonitor>,
    test: impl FnOnce(&mut Gpu) -> Result<()>,
) -> Result<()> {
    open(Opening::BoundedDeferred(key), monitor, test)
}

/// Dormant, explicit pilot only: pinned device, deferred bounded memory,
/// one intermediate and at most 720p internal geometry. Rendering is
/// permitted only via live budget policy which separately opts in to
/// missing counters. No normal opening, benchmark or desktop caller uses
/// this API automatically.
pub fn run_on_bounded_deferred_without_counter(
    key: DeviceKey,
    test: impl FnOnce(&mut Gpu) -> Result<()>,
) -> Result<()> {
    if key.device_uuid == [0; 16] || key.driver_uuid == [0; 16] {
        return Err("missing stable GPU/driver identity".into());
    }
    open(Opening::BoundedDeferredWithoutCounter(key), None, test)
}

#[derive(Clone, Copy)]
enum Opening {
    Legacy(Option<DeviceKey>),
    Deferred(DeviceKey),
    BoundedDeferred(DeviceKey),
    BoundedDeferredWithoutCounter(DeviceKey),
}

impl Opening {
    fn key(self) -> Option<DeviceKey> {
        match self {
            Self::Legacy(key) => key,
            Self::Deferred(key)
            | Self::BoundedDeferred(key)
            | Self::BoundedDeferredWithoutCounter(key) => Some(key),
        }
    }

    fn allows_unavailable_counter(self) -> bool {
        matches!(self, Self::BoundedDeferredWithoutCounter(_))
    }

    fn frame_ceiling(self) -> Option<u64> {
        matches!(self, Self::BoundedDeferred(_) | Self::BoundedDeferredWithoutCounter(_))
            .then_some(BYTES)
    }

    fn check_pilot_geometry(self, width: u32, height: u32, slots: usize) -> Result<()> {
        if self.allows_unavailable_counter()
            && (width == 0 || height == 0 || width > 1280 || height > 720 || slots != 1)
        {
            return Err("no-counter pilot requires one slot and at most 1280x720 internal".into());
        }
        Ok(())
    }

    fn check_pilot_render(self, live: bool, policy_opt_in: bool) -> Result<()> {
        if self.allows_unavailable_counter() && (!live || !policy_opt_in) {
            return Err("no-counter pilot requires explicit live budget policy".into());
        }
        Ok(())
    }

    fn reservation_limits(self, mut limits: capacity::Limits) -> capacity::Limits {
        if let Some(ceiling) = self.frame_ceiling() {
            limits.storage_range = limits.storage_range.min(ceiling);
            limits.max_allocation = limits.max_allocation.min(ceiling);
        }
        limits
    }

    fn ensure_releasable(self, pending: bool) -> Result<()> {
        if pending {
            return Err(capacity::Rejection::InFlight.into());
        }
        if matches!(self, Self::Legacy(_)) {
            return Err("idle frame release requires a deferred opening".into());
        }
        Ok(())
    }

    fn initial_bytes(self, limits: capacity::Limits, measured: bool) -> Result<Option<u64>> {
        if self.frame_ceiling().is_some() {
            return Ok(None);
        }
        if matches!(self, Self::Deferred(_)) {
            if !measured {
                return Err("deferred frame storage requires VK_EXT_memory_budget".into());
            }
            return Ok(None);
        }
        let fixed = capacity::checked(
            MAX_WIDTH as u32,
            MAX_HEIGHT as u32,
            MAX_SLOTS as u32,
            Grid::Native8,
            limits,
        )?;
        if fixed.buffer_bytes != BYTES {
            return Err("QHD layout mismatch".into());
        }
        Ok(Some(BYTES))
    }

    fn check_prepared(
        self,
        prepared: Option<(u32, u32, u32)>,
        width: u32,
        height: u32,
        slots: usize,
    ) -> Result<()> {
        self.check_pilot_geometry(width, height, slots)?;
        if matches!(self, Self::Legacy(_))
            && width <= MAX_WIDTH as u32
            && height <= MAX_HEIGHT as u32
        {
            return Ok(());
        }
        if !prepared
            .is_some_and(|(pw, ph, count)| (pw, ph) == (width, height) && slots <= count as usize)
        {
            return Err(
                "call ensure_capacity for this extent and slot count before rendering".into(),
            );
        }
        Ok(())
    }
}

fn open(
    opening: Opening,
    monitor: Option<LoadMonitor>,
    test: impl FnOnce(&mut Gpu) -> Result<()>,
) -> Result<()> {
    with_instance(|instance| {
        let mut gpu = unsafe { Gpu::new(instance, opening, monitor) }?;
        test(&mut gpu)
    })
}

#[derive(Default)]
struct Handles {
    frames: Frames,
    layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    shader: vk::ShaderModule,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    flow_pipeline: vk::Pipeline,
    confidence_pipeline: vk::Pipeline,
    flow_confidence_pipeline: vk::Pipeline,
    swapped_pipelines: [vk::Pipeline; 4],
    commands: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    queries: vk::QueryPool,
}
/// The result of polling a previously expired synchronous live dispatch.
/// No late RGB data is recovered or submitted, even when the fence signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveCompletion {
    Idle,
    InFlightDiscarded,
    ReclaimedDiscarded,
}
#[derive(Default)]
struct PendingFence {
    pending: bool,
}
impl PendingFence {
    fn is_pending(&self) -> bool {
        self.pending
    }
    fn submitted(&mut self) {
        debug_assert!(!self.pending);
        self.pending = true;
    }
    fn completed(&mut self) {
        self.pending = false;
    }
    fn poll(&mut self, probe: impl FnOnce() -> Result<bool>) -> Result<LiveCompletion> {
        if !self.pending {
            return Ok(LiveCompletion::Idle);
        }
        if probe()? {
            self.completed();
            Ok(LiveCompletion::ReclaimedDiscarded)
        } else {
            Ok(LiveCompletion::InFlightDiscarded)
        }
    }
}

/// A final worker stop occurred while a submitted fence was still pending.
/// This does not acknowledge, reclaim or release any mapped resources. The
/// GPU-owning worker must exit (and tear down its device on that thread).
#[derive(Debug)]
pub struct LiveWorkerRetirePending;

impl std::fmt::Display for LiveWorkerRetirePending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("worker stopping with an unreclaimed GPU fence")
    }
}
impl std::error::Error for LiveWorkerRetirePending {}

fn reclaim_worker_fence(
    mut poll: impl FnMut() -> Result<LiveCompletion>,
    mut final_stop: impl FnMut() -> bool,
    mut backoff: impl FnMut(),
) -> Result<()> {
    loop {
        match poll()? {
            LiveCompletion::Idle | LiveCompletion::ReclaimedDiscarded => return Ok(()),
            LiveCompletion::InFlightDiscarded if final_stop() => {
                return Err(LiveWorkerRetirePending.into());
            }
            LiveCompletion::InFlightDiscarded => backoff(),
        }
    }
}

pub struct Gpu {
    instance: Arc<InstanceOwner>,
    physical: vk::PhysicalDevice,
    opening: Opening,
    prepared: Option<(u32, u32, u32)>,
    queue: vk::Queue,
    device: Device,
    objects: Handles,
    adapter: Adapter,
    monitor: Option<LoadMonitor>,
    nvml: Option<crate::nvml::Monitor>,
    live: bool,
    last_limiter_wait: std::time::Duration,
    pending: PendingFence,
    previous: Option<((usize, usize), usize, u8)>,
    cached_source: Option<CachedSource>,
    timestamp_bits: u32,
    period_ns: f64,
}
impl Drop for Gpu {
    fn drop(&mut self) {
        let d = &self.device;
        let o = &self.objects;
        unsafe {
            let _ = d.device_wait_idle();
            d.destroy_fence(o.fence, None);
            d.destroy_query_pool(o.queries, None);
            d.destroy_command_pool(o.commands, None);
            for pipeline in o.swapped_pipelines {
                d.destroy_pipeline(pipeline, None);
            }
            d.destroy_pipeline(o.flow_confidence_pipeline, None);
            d.destroy_pipeline(o.confidence_pipeline, None);
            d.destroy_pipeline(o.flow_pipeline, None);
            d.destroy_pipeline(o.pipeline, None);
            d.destroy_pipeline_layout(o.pipeline_layout, None);
            d.destroy_shader_module(o.shader, None);
            d.destroy_descriptor_pool(o.pool, None);
            d.destroy_descriptor_set_layout(o.layout, None);
            // Drop the buffer before destroying its owning device.
            drop(std::mem::take(&mut self.objects.frames));
            d.destroy_device(None);
        }
    }
}

impl Gpu {
    pub fn adapter(&self) -> &Adapter {
        &self.adapter
    }

    fn utilization(&self) -> Result<u32> {
        if let Some(reader) = &self.nvml {
            return Ok(reader.sample(self.adapter.key, std::time::Instant::now())?.0);
        }
        load(self.adapter.key, self.adapter.load_path.as_deref(), self.monitor)
    }

    fn budget_utilization(&self) -> Result<BusySample> {
        if self.opening.allows_unavailable_counter()
            && self.nvml.is_none()
            && self.monitor.is_none()
        {
            optional_drm_load(self.adapter.load_path.as_deref(), |path| fs::read_to_string(path))
        } else {
            // Existing numeric readers remain strict, with no silent
            // conversion of explicit monitor failure into missing.
            self.utilization().map(BusySample::Measured)
        }
    }

    unsafe fn new(
        owner: Arc<InstanceOwner>,
        opening: Opening,
        monitor: Option<LoadMonitor>,
    ) -> Result<Self> {
        let key = opening.key();
        let instance = &owner.instance;
        let (mut found, mut rejected) = adapters::discover(instance)?;
        if key.is_none() {
            found.retain(|candidate| {
                let info = &candidate.info;
                if let Err(reason) = preflight(info) {
                    rejected.push(format!("{}: {reason}", info.name));
                    return false;
                }
                true
            });
        }
        let index = adapters::select(&found, key, |candidate| candidate.info.key)
            .map_err(|why| format!("{why}. Rejections: {}", rejected.join(", ")))?;
        let adapters::Candidate { physical, info } = found.swap_remove(index);
        let nvml = device_monitor_for_opening(&info, monitor, opening)
            .map_err(|e| format!("{} [{}]: load unavailable, FG disabled: {e}", info.name, info.key))?;
        let initial = opening.initial_bytes(info.limits, info.memory_budget_supported)?;
        let family = info.family;
        println!("{} / {} FROST_OPTICAL_KEY={}", info.name, info.driver, info.key);
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let device = instance.create_device(
            physical,
            &vk::DeviceCreateInfo::default().queue_create_infos(&queues),
            None,
        )?;
        let mut gpu = Self {
            instance: owner,
            physical,
            opening,
            prepared: None,
            queue: vk::Queue::null(),
            device,
            objects: Handles::default(),
            monitor,
            nvml,
            live: false,
            last_limiter_wait: std::time::Duration::ZERO,
            pending: PendingFence::default(),
            previous: None,
            cached_source: None,
            timestamp_bits: info.timestamp_bits,
            period_ns: info.period_ns,
            adapter: info,
        };
        gpu.setup(family, initial)?;
        Ok(gpu)
    }

    unsafe fn setup(&mut self, family: u32, initial: Option<u64>) -> Result<()> {
        if let Some(bytes) = initial {
            self.objects.frames = self.allocate_frames(bytes)?;
        }
        let d = &self.device;
        let o = &mut self.objects;
        let storage = vk::DescriptorType::STORAGE_BUFFER;
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(storage)
            .descriptor_count(1)
            .stage_flags(STAGE)];
        o.layout = d.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )?;
        let sizes = [vk::DescriptorPoolSize::default()
            .ty(storage)
            .descriptor_count(1)];
        o.pool = d.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&sizes),
            None,
        )?;
        let layouts = [o.layout];
        o.set = d.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(o.pool)
                .set_layouts(&layouts),
        )?[0];
        // The deferred set stays unwritten until ensure_capacity commits its
        // first Grow. No command can use it while prepared is absent.
        if initial.is_some() {
            o.frames.bind_descriptor(d, o.set);
        }
        let code = ash::util::read_spv(&mut Cursor::new(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/midpoint.spv"
        ))))?;
        o.shader =
            d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
        let ranges = [vk::PushConstantRange::default().size(60).stage_flags(STAGE)];
        o.pipeline_layout = d.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&layouts)
                .push_constant_ranges(&ranges),
            None,
        )?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .module(o.shader)
            .stage(STAGE)
            .name(c"main");
        let info = vk::ComputePipelineCreateInfo::default()
            .layout(o.pipeline_layout)
            .stage(stage);
        o.pipeline = d
            .create_compute_pipelines(vk::PipelineCache::null(), &[info], None)
            .map_err(|(_, e)| e)?[0];
        o.commands = d.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(family),
            None,
        )?;
        o.cmd = d.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(o.commands)
                .command_buffer_count(1),
        )?[0];
        o.fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
        o.queries = d.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )?;
        self.queue = d.get_device_queue(family, 0);
        Ok(())
    }

    /// Avoid the benchmark's blocking retry loop during live playback.
    /// Keep the live 50% threshold and pass through the source when busy.
    pub fn set_live(&mut self) {
        self.live = true;
    }

    pub fn midpoint(
        &mut self,
        a: &[u8],
        b: &[u8],
        w: usize,
        h: usize,
        r: i32,
    ) -> Result<(Outcome, f64)> {
        let (mut frames, ms) = self.intermediates(a, b, w, h, r, 2)?;
        Ok((frames.remove(0), ms))
    }

    /// Chronological slots k/factor, k=1..factor-1, and GPU milliseconds
    /// for the whole dispatch. Preserve Skip slots when scheduling playback.
    pub fn intermediates(
        &mut self,
        a: &[u8],
        b: &[u8],
        w: usize,
        h: usize,
        r: i32,
        factor: u32,
    ) -> Result<(Vec<Outcome>, f64)> {
        let slots = output_count(factor)?;
        let phases = [(1, factor), (2, factor), (3, factor)];
        self.at_fractions(a, b, w, h, r, &phases[..slots])
    }

    /// One dispatch for 1..=3 strictly increasing, interior rational times.
    /// No implicit rounding, sorting or deduplication. See planner_fraction.
    pub fn at_fractions(
        &mut self,
        a: &[u8],
        b: &[u8],
        w: usize,
        h: usize,
        r: i32,
        fractions: &[(u32, u32)],
    ) -> Result<(Vec<Outcome>, f64)> {
        self.with_flow(a, b, (w, h), r, fractions, FlowOptions::default())
    }

    /// Actual allocation requested from Vulkan for the persistent frame buffer.
    pub fn allocation_bytes(&self) -> u64 {
        self.objects.frames.allocation_bytes
    }

    /// Wall time spent in the previous call's optional load-throttle sleep
    /// loop. Excludes GPU wait/fence; only non-live demos may sleep here.
    pub fn last_limiter_wait_ms(&self) -> f64 {
        self.last_limiter_wait.as_secs_f64() * 1000.0
    }

    // Build optional pipelines only on use; legacy shaders receive the
    // same input arguments and do not execute the confidence shader code.
    fn prepare_optional(
        &mut self,
        flow: bool,
        confidence: bool,
        swapped: bool,
    ) -> Result<vk::Pipeline> {
        let o = &mut self.objects;
        if !flow && !confidence && !swapped {
            return Ok(o.pipeline);
        }
        let (target, bytes): (&mut vk::Pipeline, &[u8]) = if swapped {
            let index = usize::from(flow) + 2 * usize::from(confidence);
            let bytes: &[u8] = match index {
                0 => include_bytes!(concat!(env!("OUT_DIR"), "/midpoint-swapped.spv")),
                1 => include_bytes!(concat!(env!("OUT_DIR"), "/flow-swapped.spv")),
                2 => include_bytes!(concat!(env!("OUT_DIR"), "/midpoint-confidence-swapped.spv")),
                3 => include_bytes!(concat!(env!("OUT_DIR"), "/flow-confidence-swapped.spv")),
                _ => unreachable!(),
            };
            (&mut o.swapped_pipelines[index], bytes)
        } else {
            match (flow, confidence) {
                (true, true) => (
                    &mut o.flow_confidence_pipeline,
                    include_bytes!(concat!(env!("OUT_DIR"), "/flow-confidence.spv")),
                ),
                (true, false) => (
                    &mut o.flow_pipeline,
                    include_bytes!(concat!(env!("OUT_DIR"), "/flow.spv")),
                ),
                (false, true) => (
                    &mut o.confidence_pipeline,
                    include_bytes!(concat!(env!("OUT_DIR"), "/midpoint-confidence.spv")),
                ),
                (false, false) => unreachable!(),
            }
        };
        if *target != vk::Pipeline::null() {
            return Ok(*target);
        }
        let code = ash::util::read_spv(&mut Cursor::new(bytes))?;
        let d = &self.device;
        unsafe {
            let shader =
                d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .module(shader)
                .stage(STAGE)
                .name(c"main");
            let info = vk::ComputePipelineCreateInfo::default()
                .layout(o.pipeline_layout)
                .stage(stage);
            let result = d.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            d.destroy_shader_module(shader, None);
            *target = result.map_err(|(_, err)| err)?[0];
        }
        Ok(*target)
    }

    /// Experimental flow grid. Dimensions and RGB8 layout are unchanged.
    /// The caller can query FlowOptions::grid to detect native fallback.
    pub fn with_flow(
        &mut self,
        a: &[u8],
        b: &[u8],
        (w, h): (usize, usize),
        r: i32,
        fractions: &[(u32, u32)],
        options: FlowOptions,
    ) -> Result<(Vec<Outcome>, f64)> {
        Ok(self
            .with_confidence(
                a,
                b,
                (w, h),
                r,
                fractions,
                InterpolationOptions {
                    flow: options,
                    confidence: ConfidenceOptions::default(),
                },
            )?
            .into_legacy())
    }

    /// Same geometry, layout and slot order as `at_fractions`. Uncertain
    /// slots explicitly retain Skip and report confidence if dispatched.
    pub fn with_confidence(
        &mut self,
        a: &[u8],
        b: &[u8],
        (w, h): (usize, usize),
        r: i32,
        fractions: &[(u32, u32)],
        options: InterpolationOptions,
    ) -> Result<ConfidenceBatch> {
        Ok(self
            .render_pair(
                PairInput {
                    a,
                    b,
                    size: (w, h),
                    sequence: None,
                },
                r,
                fractions,
                options,
                None,
            )?
            .batch)
    }

    /// Invalidate the previous source without dispatching GPU or borrowing data.
    pub fn reset_sequence(&mut self) {
        self.cached_source = None;
    }

    /// Invalidate cached inputs/output tags on cancel, source/capture epoch
    /// replacement, geometry change or pause. Does not wait, touch mapped
    /// memory, or claim to cancel a queue submission already in flight.
    pub fn reset_live_epoch(&mut self) -> LiveCompletion {
        self.cached_source = None;
        self.previous = None;
        if self.pending.is_pending() {
            LiveCompletion::InFlightDiscarded
        } else {
            LiveCompletion::Idle
        }
    }

    /// Exactly one nonblocking fence status probe when a previous timed-out
    /// dispatch is outstanding. A reclaimed late dispatch is ALWAYS dropped.
    /// Call on the GPU owner thread; never read/reset mapped resources while
    /// InFlightDiscarded. No probe occurs when idle.
    pub fn poll_live_completion(&mut self) -> Result<LiveCompletion> {
        let d = &self.device;
        let fence = self.objects.fence;
        let status = self
            .pending
            .poll(|| Ok(unsafe { d.get_fence_status(fence) }?))?;
        if status == LiveCompletion::ReclaimedDiscarded {
            self.cached_source = None;
            self.previous = None;
        }
        Ok(status)
    }

    /// Worker-only drain after every live request, including timeout and
    /// cancellation. Ok is the ONLY safe acknowledgement: idle or reclaimed
    /// (late output discarded), never a timed-out fence. A probe error or
    /// final_stop while pending is fatal to the worker, which must exit
    /// without acknowledgement and tear down its device on its own thread.
    /// Epoch/resize cancellation is NOT final_stop: keep draining in that
    /// case so the same worker can safely process the next epoch.
    pub fn reclaim_live_on_worker(&mut self, final_stop: impl FnMut() -> bool) -> Result<()> {
        reclaim_worker_fence(
            || self.poll_live_completion(),
            final_stop,
            || std::thread::sleep(std::time::Duration::from_millis(2)),
        )
    }

    /// Optional chronological stream: a cached second source may become the
    /// next first source after identity, geometry and exact-byte checks. No
    /// caller buffers are retained; all existing interpolation contracts apply.
    pub fn with_sequential(
        &mut self,
        pair: SequentialPair<'_>,
        r: i32,
        fractions: &[(u32, u32)],
        options: InterpolationOptions,
    ) -> Result<SequentialBatch> {
        self.render_pair(
            PairInput {
                a: pair.first.rgb,
                b: pair.second.rgb,
                size: pair.size,
                sequence: Some(SequenceMeta {
                    stream: pair.stream,
                    first: pair.first.stamp,
                    second: pair.second.stamp,
                    reset_before: pair.reset_before,
                }),
            },
            r,
            fractions,
            options,
            None,
        )
    }

    /// Explicit live budget path. Never uses the legacy 50% guard, and
    /// never sleeps to wait for lower load. Maximum-delivered can compete
    /// with the game only under the caller's measured, bounded policy.
    pub fn with_live_budget(
        &mut self,
        frames: (&[u8], &[u8]),
        size: (usize, usize),
        r: i32,
        fractions: &[(u32, u32)],
        request: LiveBudgetRequest,
        policy: &mut LiveBudgetPolicy,
    ) -> Result<ConfidenceBatch> {
        policy.start_call();
        let start = std::time::Instant::now();
        let result = self
            .render_pair(
                PairInput {
                    a: frames.0,
                    b: frames.1,
                    size,
                    sequence: None,
                },
                r,
                fractions,
                request.options,
                Some(BudgetRun {
                    policy: &mut *policy,
                    request,
                }),
            )
            .map(|r| r.batch);
        policy.finish(start.elapsed(), result.as_ref().ok());
        result
    }
    pub fn midpoint_with_budget(
        &mut self,
        a: &[u8],
        b: &[u8],
        size: (usize, usize),
        r: i32,
        request: LiveBudgetRequest,
        policy: &mut LiveBudgetPolicy,
    ) -> Result<ConfidenceBatch> {
        self.with_live_budget((a, b), size, r, &[(1, 2)], request, policy)
    }

    fn render_pair(
        &mut self,
        input: PairInput<'_>,
        r: i32,
        fractions: &[(u32, u32)],
        options: InterpolationOptions,
        mut budget: Option<BudgetRun<'_>>,
    ) -> Result<SequentialBatch> {
        // Take metadata before ANY possible error or preflight skip; only a
        // fully verified completed batch can publish fresh reusable metadata.
        let prior = self.cached_source.take();
        self.opening.check_pilot_render(
            self.live,
            budget.as_ref().is_some_and(|run| run.policy.allows_unavailable_counter()),
        )?;
        let PairInput {
            a,
            b,
            size: (w, h),
            sequence,
        } = input;
        self.last_limiter_wait = std::time::Duration::ZERO;
        let width = u32::try_from(w).map_err(|_| capacity::Rejection::Overflow)?;
        let height = u32::try_from(h).map_err(|_| capacity::Rejection::Overflow)?;
        self.opening
            .check_prepared(self.prepared, width, height, fractions.len())?;
        if w > MAX_WIDTH || h > MAX_HEIGHT {
            validate_inputs(a, b, w, h, r)?;
        } else {
            validate(a, b, w, h, r)?;
        }
        if let Some(seq) = sequence {
            seq.validate()?;
        }
        let confidence = options.confidence;
        confidence.validate()?;
        let grid = options.flow.grid(w, h, r);
        let (density, reach) = grid.unwrap_or((0, r));
        let (phases, mut halo) = plan(fractions, reach as u32)?;
        if grid.is_some() {
            // One extra texel for the reduced grid's box filter.
            halo = halo.max((reach + 1) / 2 + 1);
        }
        if confidence.protect_ui {
            halo = halo.max(1);
        }
        let slots = fractions.len();
        // Keep the legacy admission policy while proving actual descriptor,
        // index and workgroup bounds before any host pointer arithmetic.
        let layout = capacity::geometry(
            width,
            height,
            slots as u32,
            if grid.is_some() {
                Grid::Flow16
            } else {
                Grid::Native8
            },
            self.adapter.limits,
        )?
        .within_mapping(self.objects.frames.mapped_bytes)?;
        let n = layout.area;
        let skip = |reason| SequentialBatch {
            batch: ConfidenceBatch::skipped(slots, n, reason),
            upload: UploadReport::not_uploaded(),
        };
        if confidence.skip_repeated && a == b {
            return Ok(skip(SkipReason::Repeated));
        }
        if confidence.skip_scene_change && strong_scene_change(a, b, w, h) {
            return Ok(skip(SkipReason::SceneChange));
        }
        let mut approval = None;
        if let Some(run) = budget.as_mut() {
            let Ok(sample) = self.budget_utilization() else {
                return Ok(skip(run.policy.counter_failed()));
            };
            if let BusySample::Measured(busy) = sample {
                run.policy.busy(busy);
            }
            // A deadline timeout must NOT release in-use mapped storage.
            // Poll once, without waiting or submitting more work; reclaimed
            // RGB is always discarded instead of crossing a source epoch.
            if self.poll_live_completion()? == LiveCompletion::InFlightDiscarded {
                return Ok(skip(run.policy.reject(SkipReason::Backlog)));
            }
            let remaining = run.request.deadline
                .saturating_duration_since(std::time::Instant::now());
            let decision = match sample {
                BusySample::Measured(busy) => run.policy.begin(busy, remaining, run.request.inputs),
                BusySample::Unavailable => run.policy.begin_sample(sample, remaining, run.request.inputs),
            };
            match decision {
                Ok(a) => approval = Some(a),
                Err(reason) => return Ok(skip(reason)),
            }
        } else {
            if self.live {
                match self.utilization() {
                    Err(_) => return Ok(skip(SkipReason::BudgetUnavailable)),
                    Ok(value) if value >= 50 => return Ok(skip(SkipReason::DeviceBusy)),
                    Ok(_) => {}
                }
            }
            if self.pending.is_pending() {
                return Err("previous GPU submission did not complete".into());
            }
        }
        let upload_plan =
            match candidate_source(prior, sequence, (w, h), self.objects.frames.host_cached) {
                Ok(slot) => {
                    // Metadata proves geometry and slot are valid. No submission
                    // is pending; mapped coherent memory holds the previous
                    // successfully uploaded right source in its physical slot.
                    let ptr = std::ptr::with_exposed_provenance::<u8>(self.objects.frames.mapped);
                    let cached = unsafe {
                        std::slice::from_raw_parts(ptr.add(slot.offset(a.len())), a.len())
                    };
                    UploadPlan::reuse(slot, a, cached)
                }
                Err(reason) => UploadPlan::both(a.len(), reason, 0),
            };
        let mut upload = upload_plan.report;
        let flags = confidence.flags();
        if let Some(run) = budget.as_mut() {
            let o = &self.objects;
            let ready = match (grid.is_some(), flags != 0) {
                (false, false) => true,
                (true, false) => o.flow_pipeline != vk::Pipeline::null(),
                (false, true) => o.confidence_pipeline != vk::Pipeline::null(),
                (true, true) => o.flow_confidence_pipeline != vk::Pipeline::null(),
            };
            if !ready {
                return Ok(skip(run.policy.reject(SkipReason::BudgetUnavailable)));
            }
        }
        let pipeline = self.prepare_optional(
            grid.is_some(),
            flags != 0,
            upload_plan.first == PhysicalSlot::Second,
        )?;
        let mut ticks = [0u64; 2];
        let d = &self.device;
        let o = &self.objects;
        let cmd = o.cmd;
        // Only one submission in flight. Coherent uploads precede queue submission.
        unsafe {
            if self.pending.is_pending() {
                return Err("previous GPU submission did not complete".into());
            }
            let ptr = std::ptr::with_exposed_provenance_mut::<u32>(o.frames.mapped);
            let out = layout.output_start_words;
            let len = layout.output_words;
            // Only reuse a fully verified layout. Alternating high tag bits
            // distinguish stale words without clearing all output planes.
            // Taking the state invalidates reuse on any error or skipped submit.
            let tag = match self.previous.take() {
                Some((old_size, old_slots, old_tag))
                    if (old_size, old_slots) == ((w, h), slots) =>
                {
                    old_tag ^ 64
                }
                _ => {
                    ptr.add(out).write_bytes(0, len + GUARD);
                    0
                }
            };
            let bytes = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), out * 4);
            write_sources(bytes, a, b, upload_plan);
            d.reset_command_pool(o.commands, vk::CommandPoolResetFlags::empty())?;
            d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())?;
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                o.pipeline_layout,
                0,
                &[o.set],
                &[],
            );
            let mut args = [0i32; 15];
            args[..6].copy_from_slice(&[w as i32, h as i32, reach, slots as i32, halo, tag as i32]);
            args[6..12].copy_from_slice(&phases);
            args[12] = density;
            args[13] = i32::from(options.flow.mode == FlowMode::Quality);
            args[14] = flags;
            let params = args.map(i32::to_ne_bytes);
            d.cmd_push_constants(
                cmd,
                o.pipeline_layout,
                STAGE,
                0,
                &params.as_flattened()[..if flags != 0 { 60 } else { 56 }],
            );
            d.cmd_reset_query_pool(cmd, o.queries, 0, 2);
            d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, o.queries, 0);
            let [gx, gy, gz] = layout.groups;
            d.cmd_dispatch(cmd, gx, gy, gz);
            d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, o.queries, 1);
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
            d.end_command_buffer(cmd)?;
            let uploaded_skip = |reason| SequentialBatch {
                batch: ConfidenceBatch::skipped(slots, n, reason),
                upload,
            };
            let wait_ns = if let Some(run) = budget.as_mut() {
                let sample = match self.budget_utilization() {
                    Ok(sample) => sample,
                    Err(_) => return Ok(uploaded_skip(run.policy.counter_failed())),
                };
                let remaining = run
                    .request
                    .deadline
                    .saturating_duration_since(std::time::Instant::now());
                let prior_approval = approval.expect("approved before upload");
                let decision = match sample {
                    BusySample::Measured(busy) => run.policy.recheck(busy, remaining, prior_approval),
                    BusySample::Unavailable => run.policy.recheck_sample(sample, remaining, prior_approval),
                };
                let approved = match decision {
                    Ok(a) => a,
                    Err(reason) => return Ok(uploaded_skip(reason)),
                };
                approval = Some(approved);
                let wait = approved.fence_wait(remaining);
                if wait.is_zero() {
                    return Ok(uploaded_skip(run.policy.reject(SkipReason::Deadline)));
                }
                wait.as_nanos().min(u128::from(u64::MAX)) as u64
            } else {
                // Preserve the established measured legacy path exactly.
                let mut busy = match self.utilization() {
                    Ok(value) => value,
                    Err(_) if self.live => return Ok(uploaded_skip(SkipReason::BudgetUnavailable)),
                    Err(error) => return Err(error),
                };
                let threshold = if self.live { 50 } else { 10 };
                if self.live && busy >= 50 {
                    return Ok(uploaded_skip(SkipReason::DeviceBusy));
                }
                for _ in 0..6 {
                    if busy < threshold {
                        break;
                    }
                    let start = std::time::Instant::now();
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    busy = self.utilization()?;
                    self.last_limiter_wait += start.elapsed();
                }
                if busy >= threshold {
                    return Err(format!("paused before dispatch: GPU {busy}% busy").into());
                }
                if !self.live && n > 512 {
                    println!("GPU busy before submission: {busy}%");
                }
                5_000_000_000
            };
            d.reset_fences(&[o.fence])?;
            // No budget-mode queue grows: one submit at a time; the fence is
            // polled after a timeout before any subsequent upload.
            if let Some(run) = budget.as_mut() {
                if run.request.deadline <= std::time::Instant::now() {
                    return Ok(uploaded_skip(run.policy.reject(SkipReason::Deadline)));
                }
            }
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                o.fence,
            )?;
            self.pending.submitted();
            if let Some(run) = budget.as_mut() {
                run.policy.dispatched();
            }
            // Queue submission itself can consume wall time. Recalculate
            // the remaining fence budget immediately after it, not from stale
            // pre-submit timing; zero timeout still permits a status check.
            let wait_ns = if let Some(run) = budget.as_ref() {
                approval
                    .expect("approved before submit")
                    .fence_wait(
                        run.request
                            .deadline
                            .saturating_duration_since(std::time::Instant::now()),
                    )
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64
            } else {
                wait_ns
            };
            match d.wait_for_fences(&[o.fence], true, wait_ns) {
                Ok(()) => self.pending.completed(),
                Err(vk::Result::TIMEOUT) if budget.is_some() => {
                    budget.as_mut().unwrap().policy.overrun();
                    return Ok(uploaded_skip(SkipReason::Deadline));
                }
                Err(err) => return Err(err.into()),
            }
            // A successful fence should make timestamps available, but a
            // budgeted call must not take another unbounded WAIT on a query.
            // Unknown timing is explicit (GPU output is still fence-safe).
            let query_flags = if budget.is_some() {
                vk::QueryResultFlags::TYPE_64
            } else {
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT
            };
            let measured = match d.get_query_pool_results(o.queries, 0, &mut ticks, query_flags) {
                Ok(()) => {
                    Some(elapsed_ticks(ticks, self.timestamp_bits) as f64 * self.period_ns / 1e6)
                }
                Err(vk::Result::NOT_READY) if budget.is_some() => None,
                Err(err) => return Err(err.into()),
            };
            let ms = measured.unwrap_or(0.0);
            if let Some(run) = budget.as_mut() {
                run.policy.completed(measured);
                if run.request.deadline <= std::time::Instant::now() {
                    run.policy.overrun();
                    let mut skipped = uploaded_skip(SkipReason::Deadline);
                    skipped.batch.gpu_ms = ms;
                    return Ok(skipped);
                }
            }
            // The fence and coherent host memory make output visible here.
            let words = std::slice::from_raw_parts(ptr.add(out), len + GUARD);
            let result = if words[len..].iter().any(|&v| v != 0) {
                Err("output overrun".into())
            } else {
                words[..len]
                    .chunks_exact(n)
                    .map(|words| decode_scored(words, tag, confidence.minimum_reliable_percent))
                    .collect::<Result<Vec<_>>>()
            };
            let frames = result?;
            if let Some(run) = budget.as_mut() {
                if run.request.deadline <= std::time::Instant::now() {
                    run.policy.overrun();
                    let mut skipped = uploaded_skip(SkipReason::Deadline);
                    skipped.batch.gpu_ms = ms;
                    return Ok(skipped);
                }
            }
            self.previous = Some(((w, h), slots, tag));
            // Invalidate on any Skip (including a partial batch). Only an
            // all-generated, validated result publishes the next source.
            self.cached_source = commit_source(
                sequence,
                (w, h),
                upload_plan.second,
                o.frames.host_cached,
                frames
                    .iter()
                    .all(|slot| matches!(slot.outcome, Outcome::Generated(_))),
            );
            upload.cache_committed = self.cached_source.is_some();
            Ok(SequentialBatch {
                batch: ConfidenceBatch {
                    slots: frames,
                    gpu_ms: ms,
                },
                upload,
            })
        }
    }
}
fn output_count(factor: u32) -> Result<usize> {
    if !(2..=4).contains(&factor) {
        return Err("factor must be 2, 3 or 4".into());
    }
    Ok(factor as usize - 1)
}

pub fn decode(words: &[u32]) -> Result<Outcome> {
    decode_tagged(words, 0)
}

fn decode_tagged(words: &[u32], epoch: u8) -> Result<Outcome> {
    Ok(decode_scored(words, epoch, None)?.outcome)
}
fn decode_scored(words: &[u32], epoch: u8, minimum: Option<u8>) -> Result<ConfidenceSlot> {
    if words.is_empty() {
        return Err("empty output".into());
    }
    #[cfg(target_arch = "x86_64")]
    if words.len() >= 16 && std::is_x86_feature_detected!("ssse3") {
        // Feature checked at runtime. The tail uses the scalar path.
        return unsafe { decode_ssse3(words, epoch, minimum) };
    }
    decode_scalar(words, epoch, minimum)
}
fn counted_slot(
    rgb: Vec<u8>,
    reliable: usize,
    total: usize,
    minimum: Option<u8>,
) -> ConfidenceSlot {
    let accepted = minimum.map_or(reliable * 3 >= total * 2, |p| {
        (reliable as u64) * 100 >= (total as u64) * u64::from(p)
    });
    ConfidenceSlot {
        outcome: if accepted {
            Outcome::Generated(rgb)
        } else {
            Outcome::Skip
        },
        reliable_pixels: Some(reliable),
        total_pixels: total,
        skip_reason: if accepted {
            None
        } else {
            Some(SkipReason::LowConfidence)
        },
    }
}
fn decode_scalar(words: &[u32], epoch: u8, minimum: Option<u8>) -> Result<ConfidenceSlot> {
    let mut reliable = 0usize;
    let mut invalid = false;
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(words.len() * 3)?;
    rgb.resize(words.len() * 3, 0u8);
    for (&word, pixel) in words.iter().zip(rgb.as_chunks_mut::<3>().0) {
        let [r, g, b, tag] = word.to_le_bytes();
        let tag = tag ^ epoch;
        invalid |= !(1..=2).contains(&tag);
        reliable += usize::from(tag == 2);
        *pixel = [r, g, b];
    }
    if invalid {
        return Err("missing or invalid GPU output".into());
    }
    Ok(counted_slot(rgb, reliable, words.len(), minimum))
}

// Four RGB+tag words -> twelve contiguous RGB bytes. Validate tags in
// registers and count confident lanes. An extra four bytes of capacity
// allow the final overlapping store without writing past the allocation.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn decode_ssse3(words: &[u32], epoch: u8, minimum: Option<u8>) -> Result<ConfidenceSlot> {
    use std::arch::x86_64::*;
    let shuffle = _mm_setr_epi8(0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1);
    let mut rgb = Vec::<u8>::new();
    rgb.try_reserve_exact(words.len() * 3 + 4)?;
    let mut dst = rgb.as_mut_ptr();
    let (groups, tail) = words.as_chunks::<4>();
    let mut sums = _mm_setzero_si128();
    let mut bad = _mm_setzero_si128();
    let one = _mm_set1_epi32(1);
    for group in groups {
        let v = _mm_loadu_si128(group.as_ptr().cast());
        let tag = _mm_xor_si128(_mm_srli_epi32::<24>(v), _mm_set1_epi32(epoch as i32));
        let flag = _mm_sub_epi32(tag, one);
        bad = _mm_or_si128(bad, _mm_andnot_si128(one, flag));
        sums = _mm_add_epi32(sums, flag);
        _mm_storeu_si128(dst.cast(), _mm_shuffle_epi8(v, shuffle));
        dst = dst.add(12);
    }
    if _mm_movemask_epi8(_mm_cmpeq_epi8(bad, _mm_setzero_si128())) != 0xffff {
        return Err("missing or invalid GPU output".into());
    }
    let mut counts = [0u32; 4];
    _mm_storeu_si128(counts.as_mut_ptr().cast(), sums);
    let mut reliable = counts.iter().map(|&v| v as usize).sum::<usize>();
    for &word in tail {
        let [r, g, b, raw] = word.to_le_bytes();
        match raw ^ epoch {
            1 => (),
            2 => reliable += 1,
            _ => return Err("missing or invalid GPU output".into()),
        }
        dst.cast::<[u8; 3]>().write([r, g, b]);
        dst = dst.add(3);
    }
    // Every visible byte has now been written, including the scalar tail.
    rgb.set_len(words.len() * 3);
    Ok(counted_slot(rgb, reliable, words.len(), minimum))
}

fn elapsed_ticks(ticks: [u64; 2], bits: u32) -> u64 {
    ticks[1].wrapping_sub(ticks[0]) & (u64::MAX >> (64 - bits))
}
#[cfg(test)]
mod deferred_tests {
    use super::*;
    use capacity::{plan_reservation, Limits, Rejection, ReservationPlan};

    const KEY: DeviceKey = DeviceKey {
        device_uuid: [1; 16],
        driver_uuid: [2; 16],
    };
    const SMALL: Limits = Limits {
        storage_range: 16 << 20,
        max_allocation: 16 << 20,
        max_dispatch: [65535; 3],
        coherent_heap_size: 16 << 20,
        coherent_budget_remaining: Some(16 << 20),
    };

    #[test]
    fn deferred_requires_key_and_budget_without_qhd_floor() {
        let mode = Opening::Deferred(KEY);
        assert_eq!(mode.key(), Some(KEY));
        assert!(mode.initial_bytes(SMALL, false).is_err());
        assert_eq!(mode.initial_bytes(SMALL, true).unwrap(), None);
        for key in [None, Some(KEY)] {
            let legacy = Opening::Legacy(key);
            assert_eq!(legacy.key(), key);
            assert!(legacy.initial_bytes(SMALL, true).is_err());
            let large = Limits {
                storage_range: BYTES,
                max_allocation: BYTES,
                coherent_heap_size: BYTES,
                coherent_budget_remaining: None,
                ..SMALL
            };
            assert_eq!(legacy.initial_bytes(large, false).unwrap(), Some(BYTES));
        }
    }

    #[test]
    fn bounded_deferred_requires_preparation_without_optional_budget() {
        let mode = Opening::BoundedDeferred(KEY);
        assert_eq!(mode.key(), Some(KEY));
        assert_eq!(mode.initial_bytes(SMALL, false).unwrap(), None);
        assert_eq!(mode.initial_bytes(SMALL, true).unwrap(), None);
        assert_eq!(mode.frame_ceiling(), Some(BYTES));
        assert_eq!(Opening::Deferred(KEY).frame_ceiling(), None);
        assert_eq!(mode.reservation_limits(SMALL), SMALL);
        let large = Limits {
            storage_range: u64::MAX,
            max_allocation: u64::MAX,
            coherent_heap_size: u64::MAX,
            coherent_budget_remaining: None,
            ..SMALL
        };
        let bounded = mode.reservation_limits(large);
        assert_eq!(bounded.storage_range, BYTES);
        assert_eq!(bounded.max_allocation, BYTES);
        assert_eq!(bounded.coherent_heap_size, large.coherent_heap_size);
        assert_eq!(bounded.coherent_budget_remaining, None);
        assert!(capacity::plan_reservation(
            (3840, 2160), 1, Grid::Native8, bounded, 0, false
        ).is_err());
        assert!(mode.check_prepared(None, 1280, 720, 1).is_err());
        assert!(mode.check_prepared(Some((1280, 720, 1)), 1280, 720, 1).is_ok());
        assert!(mode.check_prepared(Some((1280, 720, 1)), 1280, 720, 2).is_err());
    }

    #[test]
    fn no_counter_opening_is_pinned_bounded_and_live_policy_only() {
        let mode = Opening::BoundedDeferredWithoutCounter(KEY);
        assert_eq!(mode.key(), Some(KEY));
        assert!(mode.allows_unavailable_counter());
        assert_eq!(mode.initial_bytes(SMALL, false).unwrap(), None);
        assert_eq!(mode.frame_ceiling(), Some(BYTES));
        assert!(mode.check_pilot_geometry(1280, 720, 1).is_ok());
        for (w, h, slots) in [(0, 720, 1), (1281, 720, 1), (1280, 721, 1), (1280, 720, 2)] {
            assert!(mode.check_pilot_geometry(w, h, slots).is_err());
        }
        assert!(mode.check_prepared(None, 1280, 720, 1).is_err());
        assert!(mode.check_prepared(Some((1280, 720, 1)), 1280, 720, 1).is_ok());
        assert!(mode.check_pilot_render(false, true).is_err());
        assert!(mode.check_pilot_render(true, false).is_err());
        assert!(mode.check_pilot_render(true, true).is_ok());
        for old in [Opening::Deferred(KEY), Opening::BoundedDeferred(KEY), Opening::Legacy(None)] {
            assert!(!old.allows_unavailable_counter());
            assert!(old.check_pilot_render(false, false).is_ok());
            assert!(old.check_pilot_geometry(1920, 1080, 3).is_ok());
        }
    }

    #[test]
    fn worker_reclaim_returns_only_after_safe_completion() {
        use std::cell::Cell;
        let probes = Cell::new(0);
        let backoffs = Cell::new(0);
        let mut fence = PendingFence::default();
        reclaim_worker_fence(
            || fence.poll(|| panic!("idle must not probe")),
            || false,
            || panic!("idle must not back off"),
        ).unwrap();
        fence.submitted();
        reclaim_worker_fence(
            || fence.poll(|| {
                probes.set(probes.get() + 1);
                Ok(probes.get() == 3)
            }),
            || false,
            || backoffs.set(backoffs.get() + 1),
        ).unwrap();
        assert_eq!(probes.get(), 3);
        assert_eq!(backoffs.get(), 2);
        assert!(!fence.is_pending());
    }

    #[test]
    fn worker_stop_or_fence_error_does_not_invent_reclamation() {
        let mut fence = PendingFence::default();
        fence.submitted();
        let e = reclaim_worker_fence(
            || fence.poll(|| Ok(false)),
            || true,
            || panic!("final stop must not back off"),
        ).unwrap_err();
        assert!(e.downcast_ref::<LiveWorkerRetirePending>().is_some());
        assert!(fence.is_pending());
        let e = reclaim_worker_fence(
            || fence.poll(|| Err(vk::Result::ERROR_DEVICE_LOST.into())),
            || false,
            || panic!("lost fence must not back off"),
        ).unwrap_err();
        assert_eq!(e.downcast_ref::<vk::Result>(), Some(&vk::Result::ERROR_DEVICE_LOST));
        assert!(fence.is_pending());
    }

    #[test]
    fn idle_release_requires_deferred_and_completed_fence() {
        for mode in [Opening::Deferred(KEY), Opening::BoundedDeferred(KEY)] {
            let mut fence = PendingFence::default();
            assert!(mode.ensure_releasable(fence.is_pending()).is_ok());
            fence.submitted();
            assert!(mode.ensure_releasable(fence.is_pending()).is_err());
            assert_eq!(fence.poll(|| Ok(false)).unwrap(), LiveCompletion::InFlightDiscarded);
            assert!(mode.ensure_releasable(fence.is_pending()).is_err());
            assert_eq!(fence.poll(|| Ok(true)).unwrap(), LiveCompletion::ReclaimedDiscarded);
            assert!(mode.ensure_releasable(fence.is_pending()).is_ok());
            // release_idle_frames clears the prepared tuple; a subsequent
            // dispatch must explicitly reserve again.
            assert!(mode.check_prepared(None, 1280, 720, 1).is_err());
        }
        assert!(Opening::Legacy(None).ensure_releasable(false).is_err());
    }

    #[test]
    fn first_reservation_grows_from_zero_then_reuses() {
        let plan = |limits, bytes, pending| {
            plan_reservation((1280, 720), 1, Grid::Native8, limits, bytes, pending)
        };
        let ReservationPlan::Grow(layout) = plan(SMALL, 0, false).unwrap() else {
            panic!("empty descriptor cannot be reused");
        };
        assert_eq!(layout.buffer_bytes, 9_216_256);
        assert_eq!(plan(SMALL, 0, true), Err(Rejection::InFlight));
        let tight = Limits {
            coherent_budget_remaining: Some(layout.buffer_bytes - 1),
            ..SMALL
        };
        assert_eq!(plan(tight, 0, false), Err(Rejection::MemoryBudget));
        assert!(matches!(
            plan(tight, layout.buffer_bytes, false),
            Ok(ReservationPlan::Reuse(_))
        ));
        assert_eq!(
            plan_reservation((1920, 1080), 1, Grid::Native8, SMALL, 0, false),
            Err(Rejection::StorageRange)
        );
    }

    #[test]
    fn deferred_requires_matching_preparation_even_for_small_frames() {
        let mode = Opening::Deferred(KEY);
        let prepared = Some((1280, 720, 2));
        assert!(mode.check_prepared(None, 16, 8, 1).is_err());
        assert!(mode.check_prepared(prepared, 1280, 720, 1).is_ok());
        assert!(mode.check_prepared(prepared, 1280, 720, 2).is_ok());
        assert!(mode.check_prepared(prepared, 1280, 720, 3).is_err());
        assert!(mode.check_prepared(prepared, 720, 1280, 1).is_err());
        for key in [None, Some(KEY)] {
            let legacy = Opening::Legacy(key);
            assert!(legacy.check_prepared(None, 2560, 1440, 3).is_ok());
            assert!(legacy.check_prepared(None, 3840, 2160, 1).is_err());
            assert!(legacy
                .check_prepared(Some((3840, 2160, 1)), 3840, 2160, 1)
                .is_ok());
        }
    }
}

#[test]
fn wrap_timestamp() {
    assert_eq!(elapsed_ticks([(1 << 36) - 2, 3], 36), 5);
    assert_eq!(elapsed_ticks([u64::MAX, 0], 64), 1);
}

#[test]
fn packed_rgb_layout() {
    for n in 1..=9 {
        let input: Vec<u8> = (0..6 * n).map(|i| (i * 73 + 11) as u8).collect();
        let mut bytes = vec![0; 4 * output_start(n)];
        bytes[..input.len()].copy_from_slice(&input);
        let words: Vec<_> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        for (i, p) in input.as_chunks::<3>().0.iter().enumerate() {
            let pos = 3 * i;
            let shift = (pos % 4) * 8;
            let mut rgb = words[pos / 4] >> shift;
            if shift > 8 {
                rgb |= words[pos / 4 + 1] << (32 - shift);
            }
            assert_eq!(p, &rgb.to_le_bytes()[..3]);
        }
    }
    assert_eq!(BYTES, 66_355_456);
}

#[test]
fn slot_bounds() {
    for f in [0, 1, 5, u32::MAX] {
        assert!(output_count(f).is_err());
    }
    for f in 2..=4 {
        let slots = output_count(f).unwrap();
        assert_eq!(slots, f as usize - 1);
        for n in [1, 511, CAPACITY - 1, CAPACITY] {
            assert!((output_start(n) + n * slots + GUARD) * 4 <= BYTES as usize);
        }
    }
}

#[test]
fn validate_rationals() {
    for set in [
        &[][..],
        &[(0, 1)],
        &[(1, 0)],
        &[(5, 5)],
        &[(6, 5)],
        &[(1, 2881)],
        &[(1, 2), (2, 4)],
        &[(2, 3), (1, 3)],
        &[(1, 5), (2, 5), (3, 5), (4, 5)],
    ] {
        assert!(plan(set, 8).is_err());
    }
    assert_eq!(
        plan(&[(1, 5), (2, 5), (6, 10)], 8).unwrap(),
        ([1, 5, 2, 5, 3, 5], 7)
    );
    assert_eq!(plan(&[(1, 2880), (2879, 2880)], 8).unwrap().1, 8);
    assert_eq!(plan(&[(u32::MAX / 3, u32::MAX)], 3).unwrap().0[..2], [1, 3]);
    assert!(i32::try_from(256 * u64::from(MAX_DENOMINATOR).pow(2)).is_ok());
}

#[test]
fn planner_ns() {
    assert_eq!(planner_fraction(6_944_444, 16_666_667).unwrap(), (5, 12));
    assert_eq!(planner_fraction(13_888_888, 16_666_667).unwrap(), (5, 6));
    assert_eq!(
        planner_fraction(200_000_000, 1_000_000_000).unwrap(),
        (1, 5)
    );
    for (a, b) in [
        (0, 0),
        (0, 1),
        (1, 1),
        (3, 2),
        (1, 1_000_000_000),
        (1, u64::MAX),
    ] {
        assert!(planner_fraction(a, b).is_err());
    }
}

#[test]
fn stale_tags() {
    let valid = 0x42030201;
    assert_eq!(
        decode_tagged(&[valid], 64).unwrap(),
        Outcome::Generated(vec![1, 2, 3])
    );
    assert!(decode_tagged(&[valid, 0x02030201], 64).is_err());
    assert!(decode(&[valid]).is_err());
}

#[test]
fn decode_matches_scalar() {
    for epoch in [0u8, 64] {
        for n in 16..=64 {
            for threshold in [0, n / 3, n / 3 + 1, n] {
                let mut words: Vec<u32> = (0..n)
                    .map(|i| {
                        u32::from_le_bytes([
                            i,
                            255 - i,
                            i * 3,
                            epoch | if i < threshold { 1 } else { 2 },
                        ])
                    })
                    .collect();
                assert_eq!(
                    decode_tagged(&words, epoch).unwrap(),
                    decode_scalar(&words, epoch, None).unwrap().outcome
                );
                for index in 0..words.len() {
                    words[index] ^= 64 << 24;
                    assert!(decode_tagged(&words, epoch).is_err());
                    words[index] ^= 64 << 24;
                }
            }
        }
    }
}

#[test]
fn grid_bounds() {
    for mode in [FlowMode::Performance, FlowMode::Quality] {
        for scale in [FlowScale::Half, FlowScale::ThreeQuarters, FlowScale::Full] {
            let opt = FlowOptions { scale, mode };
            for (w, h, r) in [(15, 16, 3), (16, 15, 3), (16, 16, 0), (16, 16, 8)] {
                assert_eq!(opt.grid(w, h, r), None)
            }
            for r in 1..=3 {
                if let Some((density, reach)) = opt.grid(2560, 1440, r) {
                    assert!([8, 12, 16].contains(&density));
                    let (_, halo) = plan(&[(1, 2880), (1, 2), (2879, 2880)], reach as u32).unwrap();
                    assert!(halo.max((reach + 1) / 2 + 1) <= 6);
                } else {
                    assert_eq!(opt, FlowOptions::default());
                }
            }
        }
    }
}

#[test]
fn confidence_options_and_metadata() {
    assert!(ConfidenceOptions::default().validate().is_ok());
    let mut option = ConfidenceOptions::conservative();
    assert_eq!(option.flags(), 3);
    assert!(option.validate().is_ok());
    for p in [0, 101, 255] {
        option.minimum_reliable_percent = Some(p);
        assert!(option.validate().is_err());
    }
    let slot =
        |reliable, total, minimum| counted_slot(vec![8; total * 3], reliable, total, minimum);
    let exact = slot(2, 3, None);
    assert!(matches!(exact.outcome, Outcome::Generated(_)));
    assert_eq!(exact.reliable_pixels, Some(2));
    assert_eq!(exact.total_pixels, 3);
    let stricter = slot(2, 3, Some(75));
    assert_eq!(stricter.outcome, Outcome::Skip);
    assert_eq!(stricter.skip_reason, Some(SkipReason::LowConfidence));
    assert!(matches!(
        slot(3, 4, Some(75)).outcome,
        Outcome::Generated(_)
    ));
    for reason in [
        SkipReason::Repeated,
        SkipReason::SceneChange,
        SkipReason::DeviceBusy,
    ] {
        let batch = ConfidenceBatch::skipped(3, 128, reason);
        assert_eq!(batch.gpu_ms, 0.0);
        assert!(batch.slots.iter().all(|slot| slot.reliable_pixels.is_none()
            && slot.total_pixels == 128
            && slot.skip_reason == Some(reason)
            && slot.outcome == Outcome::Skip));
    }
}

#[test]
fn confidence_decoder_preserves_tags_and_exact_thresholds() {
    for epoch in [0, 64] {
        for n in 1..=64 {
            let words: Vec<u32> = (0..n)
                .map(|p| u32::from_le_bytes([100, 50, 5, epoch | if p % 4 == 0 { 1 } else { 2 }]))
                .collect();
            for minimum in [None, Some(1), Some(75), Some(100)] {
                let a = decode_scored(&words, epoch, minimum).unwrap();
                let b = decode_scalar(&words, epoch, minimum).unwrap();
                assert_eq!(a.outcome, b.outcome);
                assert_eq!(a.reliable_pixels, b.reliable_pixels);
                assert_eq!(a.total_pixels, b.total_pixels);
                assert_eq!(a.skip_reason, b.skip_reason);
            }
        }
    }
}

#[test]
fn scene_change_is_conservative_at_small_and_partial_sizes() {
    for (w, h) in [(1, 1), (19, 17), (80, 65)] {
        let n = w * h;
        let a = [240, 10, 5].repeat(n);
        let b = [5, 240, 5].repeat(n);
        assert!(strong_scene_change(&a, &b, w, h));
        assert!(!strong_scene_change(&a, &a, w, h));
        let mut b = a.clone();
        for i in 0..n / 4 {
            b[i * 3..i * 3 + 3].copy_from_slice(&[0, 255, 255]);
        }
        assert!(!strong_scene_change(&a, &b, w, h));
        let a: Vec<u8> = (0..n)
            .flat_map(|x| [x as u8, (x * 7) as u8, (x * 13) as u8])
            .collect();
        let mut b = a.clone();
        b.rotate_right(3);
        assert!(!strong_scene_change(&a, &b, w, h));
    }
}

#[test]
fn sequence_plan_alternates_and_preserves_odd_rgb_padding() {
    let size = (3, 5);
    let bytes = 45;
    let frames: Vec<Vec<u8>> = (0..4)
        .map(|p| (0..bytes).map(|i| (p * 53 + i * 7) as u8).collect())
        .collect();
    let mut mapped = vec![0xff; output_start(15) * 4];
    let key = StreamKey {
        session: 10,
        epoch: 1,
    };
    let stamp = |id| SourceStamp {
        id,
        timestamp_ns: 1_000 + id * 33,
    };
    let mut cache = None;
    for i in 0..3 {
        let meta = SequenceMeta {
            stream: key,
            first: stamp(i),
            second: stamp(i + 1),
            reset_before: false,
        };
        let candidate = candidate_source(cache, Some(meta), size, true);
        let first = frames[i as usize].clone(); // no caller pointer retention
        let plan = match candidate {
            Ok(slot) => UploadPlan::reuse(
                slot,
                &first,
                &mapped[slot.offset(bytes)..slot.offset(bytes) + bytes],
            ),
            Err(reason) => UploadPlan::both(bytes, reason, 0),
        };
        if i == 0 {
            assert_eq!(
                plan.report.status,
                UploadStatus::UploadedBoth(CacheMiss::NoPriorPair)
            );
            assert_eq!(plan.report.uploaded_bytes, 90);
        } else {
            assert_eq!(plan.report.status, UploadStatus::ReusedSource);
            assert_eq!(plan.report.uploaded_bytes, 45);
            assert_eq!(plan.report.compared_bytes, 45);
            assert_eq!(plan.report.reused_bytes, 45);
        }
        assert_eq!(
            plan.first,
            if i % 2 == 0 {
                PhysicalSlot::First
            } else {
                PhysicalSlot::Second
            }
        );
        write_sources(&mut mapped, &first, &frames[i as usize + 1], plan);
        assert_eq!(
            &mapped[plan.first.offset(bytes)..plan.first.offset(bytes) + bytes],
            &first
        );
        assert_eq!(
            &mapped[plan.second.offset(bytes)..plan.second.offset(bytes) + bytes],
            &frames[i as usize + 1]
        );
        assert_eq!(&mapped[90..], &[0, 0]);
        drop(first);
        cache = commit_source(Some(meta), size, plan.second, true, true);
    }
    // Retaining the same stamp cannot bypass a content mismatch, even with
    // a mutated buffer at the same address. Both sources must be uploaded.
    let mut first = frames[3].clone();
    first[0] ^= 1;
    let seq = SequenceMeta {
        stream: key,
        first: stamp(3),
        second: stamp(4),
        reset_before: false,
    };
    let slot = candidate_source(cache, Some(seq), size, true).unwrap();
    let plan = UploadPlan::reuse(
        slot,
        &first,
        &mapped[slot.offset(bytes)..slot.offset(bytes) + bytes],
    );
    assert_eq!(
        plan.report.status,
        UploadStatus::UploadedBoth(CacheMiss::ContentMismatch)
    );
    assert_eq!(plan.report.compared_bytes, 45);
    assert_eq!(plan.report.uploaded_bytes, 90);
    write_sources(&mut mapped, &first, &frames[0], plan);
    assert_eq!(&mapped[..45], &first);
    assert_eq!(&mapped[45..90], &frames[0]);
}

#[test]
fn sequence_rejects_reuse_across_session_geometry_stamp_and_reset() {
    let stamp = SourceStamp {
        id: 20,
        timestamp_ns: 500,
    };
    let key = StreamKey {
        session: 10,
        epoch: 2,
    };
    let cache = Some(CachedSource {
        stream: key,
        size: (3, 5),
        stamp,
        slot: PhysicalSlot::Second,
    });
    let seq = SequenceMeta {
        stream: key,
        first: stamp,
        second: SourceStamp {
            id: 21,
            timestamp_ns: 533,
        },
        reset_before: false,
    };
    let candidate = |meta, size, host_cached| candidate_source(cache, meta, size, host_cached);
    assert_eq!(candidate(Some(seq), (3, 5), true), Ok(PhysicalSlot::Second));
    assert_eq!(
        candidate(Some(seq), (3, 5), false),
        Err(CacheMiss::UncachedMemory)
    );
    assert_eq!(candidate(None, (3, 5), true), Err(CacheMiss::NonSequential));
    assert_eq!(
        candidate(
            Some(SequenceMeta {
                reset_before: true,
                ..seq
            }),
            (3, 5),
            true
        ),
        Err(CacheMiss::Reset)
    );
    assert_eq!(
        candidate(
            Some(SequenceMeta {
                stream: StreamKey {
                    session: 11,
                    epoch: 2
                },
                ..seq
            }),
            (3, 5),
            true
        ),
        Err(CacheMiss::DifferentStream)
    );
    assert_eq!(
        candidate(
            Some(SequenceMeta {
                stream: StreamKey {
                    session: 10,
                    epoch: 3
                },
                ..seq
            }),
            (3, 5),
            true
        ),
        Err(CacheMiss::DifferentStream)
    );
    assert_eq!(
        candidate(Some(seq), (5, 3), true),
        Err(CacheMiss::DifferentGeometry)
    );
    assert_eq!(
        candidate(
            Some(SequenceMeta {
                first: SourceStamp {
                    id: 20,
                    timestamp_ns: 499
                },
                ..seq
            }),
            (3, 5),
            true
        ),
        Err(CacheMiss::DifferentSource)
    );
    assert_eq!(
        candidate(
            Some(SequenceMeta {
                first: SourceStamp {
                    id: 19,
                    timestamp_ns: 500
                },
                ..seq
            }),
            (3, 5),
            true
        ),
        Err(CacheMiss::DifferentSource)
    );
    assert!(seq.validate().is_ok());
    assert!(SequenceMeta {
        second: seq.first,
        ..seq
    }
    .validate()
    .is_err());
    assert!(SequenceMeta {
        second: SourceStamp {
            id: 21,
            timestamp_ns: 499
        },
        ..seq
    }
    .validate()
    .is_err());
    assert!(SequenceMeta {
        second: SourceStamp {
            id: 19,
            timestamp_ns: 533
        },
        ..seq
    }
    .validate()
    .is_err());
    assert!(commit_source(Some(seq), (3, 5), PhysicalSlot::First, true, false).is_none());
    assert!(commit_source(Some(seq), (3, 5), PhysicalSlot::First, false, true).is_none());
    assert!(commit_source(None, (3, 5), PhysicalSlot::First, true, true).is_none());
    assert!(commit_source(Some(seq), (3, 5), PhysicalSlot::First, true, true).is_some());
}

#[test]
fn pending_fence_never_reclaims_before_a_signalled_probe() {
    use std::cell::Cell;
    let mut pending = PendingFence::default();
    let probes = Cell::new(0usize);
    assert_eq!(
        pending
            .poll(|| {
                probes.set(probes.get() + 1);
                Ok(true)
            })
            .unwrap(),
        LiveCompletion::Idle
    );
    assert_eq!(probes.get(), 0);
    pending.submitted();
    for _ in 0..5 {
        assert_eq!(
            pending
                .poll(|| {
                    probes.set(probes.get() + 1);
                    Ok(false)
                })
                .unwrap(),
            LiveCompletion::InFlightDiscarded
        );
        assert!(pending.is_pending());
    }
    assert_eq!(probes.get(), 5);
    assert!(pending.poll(|| Err("connection lost".into())).is_err());
    assert!(pending.is_pending()); // error cannot permit overwrite
    assert_eq!(
        pending
            .poll(|| {
                probes.set(probes.get() + 1);
                Ok(true)
            })
            .unwrap(),
        LiveCompletion::ReclaimedDiscarded
    );
    assert!(!pending.is_pending());
    assert_eq!(
        pending
            .poll(|| panic!("idle fence must not be polled"))
            .unwrap(),
        LiveCompletion::Idle
    );
    assert_eq!(probes.get(), 6);
    pending.submitted();
    pending.completed();
    assert_eq!(
        pending
            .poll(|| panic!("completed fence must not be polled"))
            .unwrap(),
        LiveCompletion::Idle
    );
}

#[test]
fn legacy_limits_and_checked_large_inputs() {
    assert!(validate(&[], &[], 3840, 2160, 3).is_err());
    assert!(validate_inputs(&[], &[], usize::MAX, 2, 1).is_err());
    assert!(validate_inputs(&[], &[], usize::MAX / 2, 1, 1).is_err());
    assert!(validate_inputs(&[], &[], 0, 1, 1).is_err());
    assert!(validate_inputs(&[1; 3], &[2; 3], 1, 1, 0).is_ok());
}
