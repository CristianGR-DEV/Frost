//! Pure capacity calculations shared by discovery and the active Vulkan path.
//! Exact checked geometry for current packed RGB8/uint output shader ABI.
//! Admission is a capacity check, never a GPU performance prediction.

pub const GUARD_WORDS: u64 = 64;
pub const MAX_SLOTS: u32 = 3;
pub const MAX_FACTOR: u64 = 2880;
// Conservatively cover group rounding, halos, search displacement and tap
// rounding in factor-scaled signed shader coordinates (group <=16, reach <=8).
const COORD_PAD: u64 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grid {
    Native8,
    Flow16,
}
impl Grid {
    fn block(self) -> u64 {
        match self {
            Self::Native8 => 8,
            Self::Flow16 => 16,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub storage_range: u64,
    pub max_allocation: u64,
    pub max_dispatch: [u32; 3],
    /// A compatible coherent memory heap's total bytes (upper bound only).
    pub coherent_heap_size: u64,
    /// Remaining usable budget from EXT_memory_budget when available, after
    /// application-reserved headroom. Unknown is never described as free RAM.
    pub coherent_budget_remaining: Option<u64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    EmptyExtent,
    SlotCount,
    Overflow,
    ShaderIndex,
    ShaderCoordinate,
    HostAddress,
    StorageRange,
    MappedRange,
    InFlight,
    AllocationLimit,
    DispatchLimit,
    HeapCapacity,
    MemoryBudget,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub area: usize,
    pub source_rgb_bytes: usize,
    pub output_start_words: usize,
    pub output_words: usize,
    pub buffer_bytes: u64,
    pub groups: [u32; 3],
    /// True only when a live heap budget was supplied (not a reservation).
    pub budget_measured: bool,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Vulkan frame layout rejected: {self:?}")
    }
}
impl std::error::Error for Rejection {}

/// The exact range includes two packed RGB8 inputs, up to three uint output
/// planes and 64 guard uints. No absolute resolution or aspect-ratio policy.
/// Use `check_allocation` again with actual vkGetBufferMemoryRequirements.size
/// and refreshed budget for the *specific memory type* immediately before
/// allocation. Vulkan allocation failure still remains possible.
pub fn checked(
    w: u32,
    h: u32,
    slots: u32,
    grid: Grid,
    limits: Limits,
) -> Result<Layout, Rejection> {
    let mut layout = geometry(w, h, slots, grid, limits)?;
    check_allocation(layout.buffer_bytes, limits)?;
    layout.budget_measured = limits.coherent_budget_remaining.is_some();
    Ok(layout)
}

/// Validate shader, descriptor and dispatch bounds without reserving or
/// charging any heap. A live memory budget applies to new allocations only.
pub fn geometry(
    w: u32,
    h: u32,
    slots: u32,
    grid: Grid,
    limits: Limits,
) -> Result<Layout, Rejection> {
    if w == 0 || h == 0 {
        return Err(Rejection::EmptyExtent);
    }
    if !(1..=MAX_SLOTS).contains(&slots) {
        return Err(Rejection::SlotCount);
    }
    let (w, h) = (u64::from(w), u64::from(h));
    let n = w.checked_mul(h).ok_or(Rejection::Overflow)?;
    let source = n.checked_mul(3).ok_or(Rejection::Overflow)?;
    let packed = n
        .checked_mul(6)
        .and_then(|v| v.checked_add(3))
        .ok_or(Rejection::Overflow)?;
    let start = packed / 4;
    let output = n.checked_mul(u64::from(slots)).ok_or(Rejection::Overflow)?;
    let words = start
        .checked_add(output)
        .and_then(|v| v.checked_add(GUARD_WORDS))
        .ok_or(Rejection::Overflow)?;
    let bytes = words.checked_mul(4).ok_or(Rejection::Overflow)?;
    // Current shader computes `(6*area+3)/4`, in SIGNED i32, before
    // indexing output. Also covers `3*(2*area-1)` and scanline offsets.
    if packed > i32::MAX as u64 || words > i32::MAX as u64 {
        return Err(Rejection::ShaderIndex);
    }
    // Fraction-scaled position + motion + last-tap rounding must fit signed i32.
    if w.max(h)
        .checked_add(COORD_PAD)
        .and_then(|v| v.checked_mul(MAX_FACTOR))
        .ok_or(Rejection::Overflow)?
        > i32::MAX as u64
    {
        return Err(Rejection::ShaderCoordinate);
    }
    if bytes > isize::MAX as u64 || source > isize::MAX as u64 {
        return Err(Rejection::HostAddress);
    }
    if bytes > limits.storage_range {
        return Err(Rejection::StorageRange);
    }
    let block = grid.block();
    let groups = [
        u32::try_from(w.div_ceil(block)).map_err(|_| Rejection::DispatchLimit)?,
        u32::try_from(h.div_ceil(block)).map_err(|_| Rejection::DispatchLimit)?,
        1,
    ];
    if groups
        .iter()
        .zip(limits.max_dispatch)
        .any(|(&n, max)| n > max)
    {
        return Err(Rejection::DispatchLimit);
    }
    Ok(Layout {
        area: n as usize,
        source_rgb_bytes: source as usize,
        output_start_words: start as usize,
        output_words: output as usize,
        buffer_bytes: bytes,
        groups,
        budget_measured: false,
    })
}

impl Layout {
    /// Pass the bound, mapped descriptor length, never the aligned allocation.
    pub fn within_mapping(self, mapped_bytes: u64) -> Result<Self, Rejection> {
        if self.buffer_bytes > mapped_bytes {
            Err(Rejection::MappedRange)
        } else {
            Ok(self)
        }
    }
}

/// A pure decision. The budget of a prospective heap is relevant only on growth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReservationPlan {
    Reuse(Layout),
    Grow(Layout),
}

pub fn plan_reservation(
    extent: (u32, u32),
    slots: u32,
    grid: Grid,
    limits: Limits,
    mapped_bytes: u64,
    pending: bool,
) -> Result<ReservationPlan, Rejection> {
    if pending {
        return Err(Rejection::InFlight);
    }
    let layout = geometry(extent.0, extent.1, slots, grid, limits)?;
    if layout.buffer_bytes <= mapped_bytes {
        return Ok(ReservationPlan::Reuse(layout));
    }
    check_allocation(layout.buffer_bytes, limits)?;
    Ok(ReservationPlan::Grow(layout))
}

/// Static ceiling for the deliberately bounded deferred mode. This is a
/// policy cap on Frost's frame storage, NOT a report of available VRAM.
/// Count actual aligned old/new allocations regardless of which heap
/// hosts them. The real per-heap checks still apply separately.
pub fn check_bounded_peak(
    new_bytes: u64,
    old_bytes: u64,
    ceiling: u64,
) -> Result<(), Rejection> {
    let peak = new_bytes
        .checked_add(old_bytes)
        .ok_or(Rejection::Overflow)?;
    if peak > ceiling {
        return Err(Rejection::AllocationLimit);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn bounded_peak_counts_alignment_and_cross_heap_replacements() {
    const CEILING: u64 = 66_355_456;
    assert!(check_bounded_peak(9_216_256, 0, CEILING).is_ok());
    assert!(check_bounded_peak(CEILING, 0, CEILING).is_ok());
    assert_eq!(
        check_bounded_peak(CEILING + 1, 0, CEILING),
        Err(Rejection::AllocationLimit)
    );
    assert!(check_bounded_peak(CEILING - 4096, 4096, CEILING).is_ok());
    assert_eq!(
        check_bounded_peak(CEILING - 4096, 4097, CEILING),
        Err(Rejection::AllocationLimit)
    );
    assert_eq!(
        check_bounded_peak(u64::MAX, 1, u64::MAX),
        Err(Rejection::Overflow)
    );
}

/// Without a live budget, at least include known simultaneous allocations
/// on the same heap. A live remaining budget already excludes the old buffer.
pub fn check_peak(
    new_bytes: u64,
    old_same_heap_bytes: u64,
    limits: Limits,
) -> Result<(), Rejection> {
    check_allocation(new_bytes, limits)?;
    let peak = new_bytes
        .checked_add(old_same_heap_bytes)
        .ok_or(Rejection::Overflow)?;
    if peak > limits.coherent_heap_size {
        return Err(Rejection::HeapCapacity);
    }
    Ok(())
}

/// Check actual allocation bytes (can exceed descriptor bytes due alignment).
/// For replacement use check_peak to include the old allocation on the same heap.
/// The remaining budget already excludes existing allocations.
pub fn check_allocation(bytes: u64, limits: Limits) -> Result<(), Rejection> {
    if bytes > limits.max_allocation {
        return Err(Rejection::AllocationLimit);
    }
    if bytes > limits.coherent_heap_size {
        return Err(Rejection::HeapCapacity);
    }
    if limits
        .coherent_budget_remaining
        .is_some_and(|budget| bytes > budget)
    {
        return Err(Rejection::MemoryBudget);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn limits() -> Limits {
        Limits {
            storage_range: 1 << 30,
            max_allocation: 1 << 30,
            max_dispatch: [65535, 65535, 65535],
            coherent_heap_size: 2 << 30,
            coherent_budget_remaining: Some(1 << 30),
        }
    }
    #[test]
    fn exact_qhd_matches_legacy_and_odd_rgb_is_padded() {
        let q = checked(2560, 1440, 3, Grid::Native8, limits()).unwrap();
        assert_eq!(q.buffer_bytes, 66_355_456);
        assert_eq!(q.groups, [320, 180, 1]);
        let odd = checked(3, 5, 1, Grid::Flow16, limits()).unwrap();
        assert_eq!(odd.source_rgb_bytes, 45);
        assert_eq!(odd.output_start_words, 23);
        assert_eq!(odd.buffer_bytes, (23 + 15 + 64) * 4);
        assert_eq!(odd.groups, [1, 1, 1]);
    }
    #[test]
    fn native_4k_and_8k_depend_on_capability_and_slot_count() {
        let l = limits();
        assert_eq!(
            checked(3840, 2160, 3, Grid::Native8, l)
                .unwrap()
                .buffer_bytes,
            149_299_456
        );
        assert_eq!(
            checked(7680, 4320, 3, Grid::Flow16, l)
                .unwrap()
                .buffer_bytes,
            597_197_056
        );
        let small = Limits {
            storage_range: 128 << 20,
            ..l
        };
        assert!(checked(3840, 2160, 2, Grid::Native8, small).is_ok());
        assert_eq!(
            checked(3840, 2160, 3, Grid::Native8, small),
            Err(Rejection::StorageRange)
        );
        assert_eq!(
            checked(7680, 4320, 1, Grid::Flow16, small),
            Err(Rejection::StorageRange)
        );
    }
    #[test]
    fn check_alignment_and_live_budget_separately() {
        let l = limits();
        let cap = checked(7680, 4320, 3, Grid::Flow16, l)
            .unwrap()
            .buffer_bytes;
        let tight = Limits {
            coherent_budget_remaining: Some(cap),
            ..l
        };
        assert!(checked(7680, 4320, 3, Grid::Flow16, tight).is_ok());
        assert_eq!(
            check_allocation(cap + 4096, tight),
            Err(Rejection::MemoryBudget)
        );
        let unknown = Limits {
            coherent_budget_remaining: None,
            ..l
        };
        assert!(
            !checked(7680, 4320, 3, Grid::Flow16, unknown)
                .unwrap()
                .budget_measured
        );
        let heap = Limits {
            coherent_heap_size: cap - 1,
            ..unknown
        };
        assert_eq!(
            checked(7680, 4320, 3, Grid::Flow16, heap),
            Err(Rejection::HeapCapacity)
        );
        let per = Limits {
            max_allocation: cap - 1,
            ..l
        };
        assert_eq!(
            checked(7680, 4320, 3, Grid::Flow16, per),
            Err(Rejection::AllocationLimit)
        );
    }
    #[test]
    fn rejects_overflow_and_shader_intermediate_indices_even_with_large_device() {
        let l = Limits {
            storage_range: u64::MAX,
            max_allocation: u64::MAX,
            max_dispatch: [u32::MAX; 3],
            coherent_heap_size: u64::MAX,
            coherent_budget_remaining: None,
        };
        assert_eq!(
            checked(u32::MAX, u32::MAX, 3, Grid::Native8, l),
            Err(Rejection::Overflow)
        );
        assert_eq!(
            checked(32768, 32768, 1, Grid::Native8, l),
            Err(Rejection::ShaderIndex)
        );
        assert_eq!(
            checked(1_000_000, 1, 1, Grid::Native8, l),
            Err(Rejection::ShaderCoordinate)
        );
        assert_eq!(
            checked(0, 1, 1, Grid::Native8, l),
            Err(Rejection::EmptyExtent)
        );
        assert_eq!(
            checked(1, 1, 4, Grid::Native8, l),
            Err(Rejection::SlotCount)
        );
    }
    #[test]
    fn dispatch_group_limit_is_grid_relative_not_dimensions_policy() {
        let l = Limits {
            max_dispatch: [100, 100, 1],
            ..limits()
        };
        assert_eq!(
            checked(1600, 1600, 1, Grid::Native8, l),
            Err(Rejection::DispatchLimit)
        );
        assert!(checked(1600, 1600, 1, Grid::Flow16, l).is_ok());
        assert_eq!(
            checked(1601, 1600, 1, Grid::Flow16, l),
            Err(Rejection::DispatchLimit)
        );
        let no_z = Limits {
            max_dispatch: [100, 100, 0],
            ..l
        };
        assert_eq!(
            checked(1, 1, 1, Grid::Native8, no_z),
            Err(Rejection::DispatchLimit)
        );
    }
}

#[test]
fn existing_mapping_does_not_consume_new_heap_budget() {
    let l = Limits {
        storage_range: 128 << 20,
        max_dispatch: [65535; 3],
        max_allocation: 256 << 20,
        coherent_heap_size: 512 << 20,
        coherent_budget_remaining: Some(0),
    };
    let layout = geometry(3840, 2160, 1, Grid::Native8, l).unwrap();
    assert_eq!(layout.buffer_bytes, 82_944_256);
    assert_eq!(
        layout.within_mapping(layout.buffer_bytes - 1),
        Err(Rejection::MappedRange)
    );
    assert_eq!(layout.within_mapping(layout.buffer_bytes), Ok(layout));
    assert_eq!(
        checked(3840, 2160, 1, Grid::Native8, l),
        Err(Rejection::MemoryBudget)
    );
    assert_eq!(
        geometry(3840, 2160, 3, Grid::Native8, l),
        Err(Rejection::StorageRange)
    );
}

#[test]
fn legacy_reservation_covers_native_and_flow() {
    let limits = Limits {
        storage_range: 128 << 20,
        max_dispatch: [65535; 3],
        max_allocation: 128 << 20,
        coherent_heap_size: 256 << 20,
        coherent_budget_remaining: None,
    };
    for grid in [Grid::Native8, Grid::Flow16] {
        for slots in 1..=MAX_SLOTS {
            for (w, h) in [(1, 1), (17, 19), (1920, 1080), (2559, 1439), (2560, 1440)] {
                let got = geometry(w, h, slots, grid, limits)
                    .unwrap()
                    .within_mapping(66_355_456)
                    .unwrap();
                let n = u64::from(w) * u64::from(h);
                assert_eq!(
                    got.buffer_bytes,
                    ((n * 6 + 3) & !3) + 4 * n * u64::from(slots) + 256
                );
                assert_eq!(got.output_words, got.area * slots as usize);
            }
        }
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::*;
    fn limits() -> Limits {
        Limits {
            storage_range: 1 << 30,
            max_allocation: 1 << 30,
            max_dispatch: [65535; 3],
            coherent_heap_size: 1 << 30,
            coherent_budget_remaining: None,
        }
    }
    #[test]
    fn growth_reuse_and_fence() {
        let l = limits();
        let qhd = 66_355_456;
        let need = plan_reservation((3840, 2160), 3, Grid::Native8, l, qhd, false).unwrap();
        let ReservationPlan::Grow(next) = need else {
            panic!("4K X4 needs growth")
        };
        assert_eq!(next.buffer_bytes, 149_299_456);
        let full = Limits {
            coherent_budget_remaining: Some(0),
            ..l
        };
        for extent in [(2560, 1440), (3840, 2160)] {
            assert!(matches!(
                plan_reservation(extent, 3, Grid::Native8, full, next.buffer_bytes, false),
                Ok(ReservationPlan::Reuse(_))
            ));
            assert_eq!(
                plan_reservation(extent, 3, Grid::Native8, l, qhd, true),
                Err(Rejection::InFlight)
            );
        }
        assert_eq!(
            plan_reservation((3840, 2160), 3, Grid::Native8, full, qhd, false),
            Err(Rejection::MemoryBudget)
        );
    }
    #[test]
    fn aligned_peak_is_not_double_charged() {
        let l = Limits {
            coherent_heap_size: 256,
            coherent_budget_remaining: Some(192),
            ..limits()
        };
        assert_eq!(check_peak(192, 64, l), Ok(()));
        assert_eq!(check_peak(192, 65, l), Err(Rejection::HeapCapacity));
        assert_eq!(check_peak(193, 0, l), Err(Rejection::MemoryBudget));
        assert_eq!(check_peak(192, u64::MAX, l), Err(Rejection::Overflow));
        let unknown = Limits {
            coherent_budget_remaining: None,
            ..l
        };
        assert_eq!(check_peak(256, 0, unknown), Ok(()));
        assert_eq!(check_peak(256, 1, unknown), Err(Rejection::HeapCapacity));
    }
    #[test]
    fn descriptor_padding_is_not_mapped_capacity() {
        let l = limits();
        let layout = geometry(17, 19, 2, Grid::Flow16, l).unwrap();
        assert_eq!(layout.groups, [2, 2, 1]);
        assert!(matches!(
            plan_reservation((17, 19), 2, Grid::Flow16, l, layout.buffer_bytes - 1, false),
            Ok(ReservationPlan::Grow(_))
        ));
        let small = Limits {
            storage_range: 128 << 20,
            ..l
        };
        assert_eq!(
            plan_reservation((3840, 2160), 3, Grid::Native8, small, 0, false),
            Err(Rejection::StorageRange)
        );
        assert!(plan_reservation((3840, 2160), 2, Grid::Native8, small, 0, false).is_ok());
    }
}
