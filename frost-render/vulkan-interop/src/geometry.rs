//! CPU-only planning for a future attached high-resolution transport. No
//! display, allocations, GPU queries or production integration occur here.
//! Capacity acceptance is not evidence that the route can sustain a frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub width: u32,
    pub height: u32,
}
impl Extent {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
    pub fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
    fn nonzero(self) -> bool {
        self.width != 0 && self.height != 0
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratio {
    numerator: u16,
    denominator: u16,
}
impl Ratio {
    pub const NATIVE: Self = Self {
        numerator: 1,
        denominator: 1,
    };
    pub const QUALITY: Self = Self {
        numerator: 2,
        denominator: 3,
    };
    pub const HALF: Self = Self {
        numerator: 1,
        denominator: 2,
    };
    pub fn new(numerator: u16, denominator: u16) -> Result<Self, Error> {
        if numerator == 0 || denominator == 0 || numerator > denominator {
            return Err(Error::InvalidRatio);
        }
        Ok(Self {
            numerator,
            denominator,
        })
    }
    pub fn percent(p: u8) -> Result<Self, Error> {
        Self::new(u16::from(p), 100)
    }
    /// Independent pixel-center geometry rounding to the nearest dimension,
    /// preserving aspect ratio up to one pixel of rounding. Never upscale.
    fn resolve(self, output: Extent) -> Extent {
        let dim = |d: u32| {
            ((u64::from(d) * u64::from(self.numerator) + u64::from(self.denominator) / 2)
                / u64::from(self.denominator))
            .max(1) as u32
        };
        Extent::new(dim(output.width), dim(output.height))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportLimits {
    selected_output: Extent,
    backend_max: Extent,
    max_frame_bytes: u64,
}
impl TransportLimits {
    /// Real display/framebuffer extent is the logical ceiling, and the backend
    /// must supply its own dimensions and per-frame payload budget explicitly.
    /// The X11 protocol uses u16 width/height and signed destination y.
    pub fn from_selected_output(
        selected_output: Extent,
        backend_max: Extent,
        max_frame_bytes: u64,
    ) -> Result<Self, Error> {
        if !selected_output.nonzero() || !backend_max.nonzero() || max_frame_bytes == 0 {
            return Err(Error::TransportDimensions {
                requested: selected_output,
            });
        }
        Ok(Self {
            selected_output,
            backend_max,
            max_frame_bytes,
        })
    }
    /// X11 CPU transport convenience. `max_pixels` comes from the caller's
    /// explicit payload/resource budget, not the display marketing name.
    pub fn for_monitor(monitor: Extent, max_pixels: u64) -> Result<Self, Error> {
        Self::from_selected_output(
            monitor,
            Extent::new(u16::MAX as u32, i16::MAX as u32 + 1),
            max_pixels.checked_mul(4).ok_or(Error::Overflow)?,
        )
    }
    fn validate(self, e: Extent) -> Result<(), Error> {
        if e.width < 160
            || e.height < 90
            || e.width > self.selected_output.width
            || e.height > self.selected_output.height
            || e.width > self.backend_max.width
            || e.height > self.backend_max.height
            || e.width > u16::MAX as u32
            || e.height > i16::MAX as u32 + 1
        {
            return Err(Error::TransportDimensions { requested: e });
        }
        let needed = e.pixels().checked_mul(4).ok_or(Error::Overflow)?;
        if needed > self.max_frame_bytes {
            return Err(Error::FrameBytes {
                needed,
                limit: self.max_frame_bytes,
            });
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generation {
    Off,
    Optical { maximum: Extent },
}
impl Generation {
    /// Current validated host-buffer optical backend, not a display ceiling.
    pub const CURRENT_OPTICAL: Self = Self::Optical {
        maximum: Extent::new(2560, 1440),
    };
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRatio,
    ProcessingGeometry { requested: Extent, source: Extent },
    TransportDimensions { requested: Extent },
    OpticalDimensions { requested: Extent, maximum: Extent },
    FrameBytes { needed: u64, limit: u64 },
    TransportRate { needed: u64, limit: u64 },
    RuntimeDeadline { measured_ns: u64, limit_ns: u64 },
    Overflow,
    RequestLimit,
    BufferLength { expected: u64, actual: u64 },
    CpuBudget { needed: u64, limit: u64 },
    CacheBudget { needed: u64, limit: u64 },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachedPlan {
    pub actual_output: Extent,
    pub optical_input: Extent,
    pub source_bgrx_bytes: u64,
    pub output_bgrx_bytes: u64,
    pub processing_rgb_bytes: u64,
}
impl AttachedPlan {
    /// For attached X11 the selected client rect is both capture source and
    /// output. Never substitute monitor dimensions or another display.
    pub fn new(
        selected_client: Extent,
        relative: Ratio,
        generation: Generation,
        limits: TransportLimits,
    ) -> Result<Self, Error> {
        Self::from_extents(
            selected_client,
            relative.resolve(selected_client),
            generation,
            limits,
        )
    }
    /// Existing fixed-height/bounds profiles may pass their exact previously
    /// resolved geometry. Still reject unrequested enlargement or aspect
    /// distortion before allocating. Allow rounding of one source-axis pixel.
    pub fn from_extents(
        selected_client: Extent,
        input: Extent,
        generation: Generation,
        limits: TransportLimits,
    ) -> Result<Self, Error> {
        limits.validate(selected_client)?;
        let a = u64::from(input.width) * u64::from(selected_client.height);
        let b = u64::from(input.height) * u64::from(selected_client.width);
        if !input.nonzero()
            || input.width > selected_client.width
            || input.height > selected_client.height
            || a.abs_diff(b) > u64::from(selected_client.width.max(selected_client.height))
        {
            return Err(Error::ProcessingGeometry {
                requested: input,
                source: selected_client,
            });
        }
        if let Generation::Optical { maximum } = generation {
            if !maximum.nonzero() || input.width > maximum.width || input.height > maximum.height {
                return Err(Error::OpticalDimensions {
                    requested: input,
                    maximum,
                });
            }
        }
        let source_bgrx_bytes = selected_client
            .pixels()
            .checked_mul(4)
            .ok_or(Error::Overflow)?;
        let processing_rgb_bytes = input.pixels().checked_mul(3).ok_or(Error::Overflow)?;
        Ok(Self {
            actual_output: selected_client,
            optical_input: input,
            source_bgrx_bytes,
            output_bgrx_bytes: source_bgrx_bytes,
            processing_rgb_bytes,
        })
    }
    /// Lower bound for protocol payload, not measured bandwidth, FPS or total
    /// bus traffic. Includes full GetImage and full PutImage regardless of FG
    /// working resolution, excludes copies, framing, caches and compositor.
    pub fn cpu_transport_bytes_per_second(
        self,
        capture_fps: u32,
        present_fps: u32,
    ) -> Result<u64, Error> {
        self.source_bgrx_bytes
            .checked_mul(u64::from(capture_fps))
            .and_then(|a| {
                self.output_bgrx_bytes
                    .checked_mul(u64::from(present_fps))
                    .and_then(|b| a.checked_add(b))
            })
            .ok_or(Error::Overflow)
    }
    /// Optional explicit runtime policy, based on a measured/configured payload
    /// budget, not hardware name or theoretical bus capability.
    pub fn within_transport_rate_budget(
        self,
        capture_fps: u32,
        present_fps: u32,
        limit: u64,
    ) -> Result<u64, Error> {
        let needed = self.cpu_transport_bytes_per_second(capture_fps, present_fps)?;
        if needed > limit {
            return Err(Error::TransportRate { needed, limit });
        }
        Ok(needed)
    }
    /// The caller compares measured per-frame P95 to its deadline. Unknown
    /// timings cannot be represented as a fictitious successful zero sample.
    pub fn within_measured_deadline(measured_ns: u64, limit_ns: u64) -> Result<(), Error> {
        if measured_ns > limit_ns || limit_ns == 0 {
            return Err(Error::RuntimeDeadline {
                measured_ns,
                limit_ns,
            });
        }
        Ok(())
    }
    /// Conservative explicit count of simultaneously live CPU payloads; caller
    /// must account additionally for row taps, allocator, X server, driver and
    /// GPU buffers. No implicit min-cache floor that exceeds the budget.
    pub fn cpu_payload_bytes(
        self,
        source_buffers: u32,
        output_buffers: u32,
        rgb_frames: u32,
        full_rgb_intermediate: bool,
    ) -> Result<u64, Error> {
        let add = |a: u64, b: u64| a.checked_add(b).ok_or(Error::Overflow);
        let mul = |a: u64, b: u32| a.checked_mul(u64::from(b)).ok_or(Error::Overflow);
        let mut bytes = add(
            mul(self.source_bgrx_bytes, source_buffers)?,
            mul(self.output_bgrx_bytes, output_buffers)?,
        )?;
        bytes = add(bytes, mul(self.processing_rgb_bytes, rgb_frames)?)?;
        if full_rgb_intermediate {
            bytes = add(
                bytes,
                self.actual_output
                    .pixels()
                    .checked_mul(3)
                    .ok_or(Error::Overflow)?,
            )?;
        }
        Ok(bytes)
    }
    pub fn within_cpu_payload_budget(
        self,
        source_buffers: u32,
        output_buffers: u32,
        rgb_frames: u32,
        full_rgb_intermediate: bool,
        limit: u64,
    ) -> Result<u64, Error> {
        let needed = self.cpu_payload_bytes(
            source_buffers,
            output_buffers,
            rgb_frames,
            full_rgb_intermediate,
        )?;
        if needed > limit {
            return Err(Error::CpuBudget { needed, limit });
        }
        Ok(needed)
    }
    pub fn cache_slots(self, min: u32, max: u32, limit: u64) -> Result<u32, Error> {
        if min == 0 || max < min {
            return Err(Error::CacheBudget {
                needed: u64::MAX,
                limit,
            });
        }
        let needed = self
            .processing_rgb_bytes
            .checked_mul(u64::from(min))
            .ok_or(Error::Overflow)?;
        if needed > limit {
            return Err(Error::CacheBudget { needed, limit });
        }
        Ok((limit / self.processing_rgb_bytes).min(u64::from(max)) as u32)
    }
}

/// Upload requests account for the existing conservative 64-byte header
/// reserve, protocol length in 4-byte words, u16 width/height and i16 y offset.
/// Exact input length must be checked before processing any chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PutImagePlan {
    extent: Extent,
    row_bytes: u64,
    rows: u32,
    expected_bytes: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub y: i16,
    pub height: u16,
    pub start: usize,
    pub end: usize,
}
impl PutImagePlan {
    pub fn new(extent: Extent, max_request_words: u32, actual_bytes: u64) -> Result<Self, Error> {
        if !extent.nonzero()
            || extent.width > u16::MAX as u32
            || extent.height > i16::MAX as u32 + 1
        {
            return Err(Error::TransportDimensions { requested: extent });
        }
        let row_bytes = u64::from(extent.width) * 4;
        let expected_bytes = row_bytes
            .checked_mul(u64::from(extent.height))
            .ok_or(Error::Overflow)?;
        if actual_bytes != expected_bytes {
            return Err(Error::BufferLength {
                expected: expected_bytes,
                actual: actual_bytes,
            });
        }
        usize::try_from(expected_bytes).map_err(|_| Error::Overflow)?;
        let rows = (u64::from(max_request_words) * 4).saturating_sub(64) / row_bytes;
        if rows == 0 {
            return Err(Error::RequestLimit);
        }
        Ok(Self {
            extent,
            row_bytes,
            rows: rows.min(u64::from(extent.height)) as u32,
            expected_bytes,
        })
    }
    pub fn chunk_count(self) -> u32 {
        self.extent.height.div_ceil(self.rows)
    }
    pub fn chunk(self, index: u32) -> Option<Chunk> {
        if index >= self.chunk_count() {
            return None;
        }
        let y = index * self.rows;
        let h = self.rows.min(self.extent.height - y);
        Some(Chunk {
            y: y as i16,
            height: h as u16,
            start: (u64::from(y) * self.row_bytes) as usize,
            end: (u64::from(y + h) * self.row_bytes) as usize,
        })
    }
    pub fn expected_bytes(self) -> u64 {
        self.expected_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan(e: Extent, r: Ratio, g: Generation) -> Result<AttachedPlan, Error> {
        AttachedPlan::new(
            e,
            r,
            g,
            TransportLimits::from_selected_output(e, Extent::new(8192, 8192), 256 * 1024 * 1024)?,
        )
    }
    #[test]
    fn exact_relative_processing_no_clamp() {
        let e = Extent::new(3840, 2160);
        for (r, expected) in [
            (Ratio::HALF, Extent::new(1920, 1080)),
            (Ratio::QUALITY, Extent::new(2560, 1440)),
            (Ratio::percent(66).unwrap(), Extent::new(2534, 1426)),
        ] {
            let p = plan(e, r, Generation::CURRENT_OPTICAL).unwrap();
            assert_eq!(p.actual_output, e);
            assert_eq!(p.optical_input, expected);
        }
        for (r, requested) in [
            (Ratio::NATIVE, e),
            (Ratio::percent(75).unwrap(), Extent::new(2880, 1620)),
            (Ratio::percent(67).unwrap(), Extent::new(2573, 1447)),
        ] {
            assert_eq!(
                plan(e, r, Generation::CURRENT_OPTICAL),
                Err(Error::OpticalDimensions {
                    requested,
                    maximum: Extent::new(2560, 1440)
                })
            );
        }
        assert_eq!(
            plan(e, Ratio::NATIVE, Generation::Off)
                .unwrap()
                .optical_input,
            e
        );
        assert!(Ratio::percent(0).is_err());
        assert!(Ratio::percent(101).is_err());
    }
    #[test]
    fn actual_client_aspect_and_limits() {
        for (e, i) in [
            (Extent::new(2560, 1440), Extent::new(1707, 960)),
            (Extent::new(1920, 1080), Extent::new(1280, 720)),
            (Extent::new(3440, 1440), Extent::new(2293, 960)),
            (Extent::new(1920, 1200), Extent::new(1280, 800)),
        ] {
            assert_eq!(
                plan(e, Ratio::QUALITY, Generation::CURRENT_OPTICAL)
                    .unwrap()
                    .optical_input,
                i
            );
        }
        assert!(plan(Extent::new(2160, 3840), Ratio::NATIVE, Generation::Off).is_ok());
        for e in [
            Extent::new(8193, 90),
            Extent::new(0, 0),
            Extent::new(159, 90),
        ] {
            assert_eq!(
                plan(e, Ratio::HALF, Generation::Off),
                Err(Error::TransportDimensions { requested: e })
            );
        }
        assert!(AttachedPlan::new(
            Extent::new(3840, 2160),
            Ratio::HALF,
            Generation::Off,
            TransportLimits::from_selected_output(
                Extent::new(2560, 1440),
                Extent::new(8192, 8192),
                256 * 1024 * 1024
            )
            .unwrap()
        )
        .is_err());
    }
    #[test]
    fn exact_throughput_and_memory_floor() {
        let e = Extent::new(3840, 2160);
        let p = plan(e, Ratio::HALF, Generation::CURRENT_OPTICAL).unwrap();
        assert_eq!(p.source_bgrx_bytes, 33_177_600);
        assert_eq!(p.processing_rgb_bytes, 6_220_800);
        assert_eq!(
            p.cpu_transport_bytes_per_second(30, 60).unwrap(),
            2_985_984_000
        );
        assert_eq!(p.cpu_payload_bytes(1, 1, 4, false).unwrap(), 91_238_400);
        assert!(p
            .within_cpu_payload_budget(1, 1, 4, false, 64 * 1024 * 1024)
            .is_err());
        assert_eq!(p.cache_slots(4, 24, 64 * 1024 * 1024).unwrap(), 10);
        let n = plan(e, Ratio::NATIVE, Generation::Off).unwrap();
        assert!(n.cache_slots(4, 24, 64 * 1024 * 1024).is_err());
        assert_eq!(
            p.cpu_transport_bytes_per_second(30, 60),
            n.cpu_transport_bytes_per_second(30, 60)
        );
    }
    #[test]
    fn legacy_resolved_extents_checked_without_resampling() {
        let e = Extent::new(3440, 1440);
        let l = TransportLimits::for_monitor(e, e.pixels()).unwrap();
        let i = Extent::new(1720, 720);
        assert_eq!(
            AttachedPlan::from_extents(e, i, Generation::CURRENT_OPTICAL, l)
                .unwrap()
                .optical_input,
            i
        );
        for input in [
            Extent::new(1920, 1080),
            Extent::new(3441, 1440),
            Extent::new(0, 0),
        ] {
            assert_eq!(
                AttachedPlan::from_extents(e, input, Generation::Off, l),
                Err(Error::ProcessingGeometry {
                    requested: input,
                    source: e
                })
            );
        }
        assert!(TransportLimits::for_monitor(e, u64::MAX).is_err());
    }
    #[test]
    fn eight_k_selected_native_is_not_a_fixed_limit() {
        let e = Extent::new(7680, 4320);
        let cap = TransportLimits::from_selected_output(e, e, 256 * 1024 * 1024).unwrap();
        let native = AttachedPlan::new(e, Ratio::NATIVE, Generation::Off, cap).unwrap();
        assert_eq!(native.actual_output, e);
        assert_eq!(native.source_bgrx_bytes, 132_710_400);
        let working = AttachedPlan::new(
            e,
            Ratio::new(1, 3).unwrap(),
            Generation::CURRENT_OPTICAL,
            cap,
        )
        .unwrap();
        assert_eq!(working.optical_input, Extent::new(2560, 1440));
        assert_eq!(
            working.cpu_transport_bytes_per_second(30, 60).unwrap(),
            11_943_936_000
        );
        assert_eq!(
            working.within_transport_rate_budget(30, 60, 3_000_000_000),
            Err(Error::TransportRate {
                needed: 11_943_936_000,
                limit: 3_000_000_000
            })
        );
        assert_eq!(
            AttachedPlan::new(e, Ratio::HALF, Generation::CURRENT_OPTICAL, cap),
            Err(Error::OpticalDimensions {
                requested: Extent::new(3840, 2160),
                maximum: Extent::new(2560, 1440)
            })
        );
        let budget = TransportLimits::from_selected_output(e, e, 64 * 1024 * 1024).unwrap();
        assert_eq!(
            AttachedPlan::new(e, Ratio::NATIVE, Generation::Off, budget),
            Err(Error::FrameBytes {
                needed: 132_710_400,
                limit: 64 * 1024 * 1024
            })
        );
        let backend =
            TransportLimits::from_selected_output(e, Extent::new(4096, 4096), 256 * 1024 * 1024)
                .unwrap();
        assert_eq!(
            AttachedPlan::new(e, Ratio::NATIVE, Generation::Off, backend),
            Err(Error::TransportDimensions { requested: e })
        );
        let p = PutImagePlan::new(e, 65535, e.pixels() * 4).unwrap();
        assert_eq!(
            p.chunk(p.chunk_count() - 1).unwrap().end as u64,
            e.pixels() * 4
        );
        assert!(AttachedPlan::within_measured_deadline(18_000_000, 16_666_667).is_err());
    }
    #[test]
    fn upload_chunks_cover_frame_exactly() {
        let e = Extent::new(3840, 2160);
        let p = PutImagePlan::new(e, 65535, e.pixels() * 4).unwrap();
        assert_eq!(p.chunk_count(), 128);
        let mut next = 0;
        for i in 0..p.chunk_count() {
            let c = p.chunk(i).unwrap();
            assert_eq!(c.start, next);
            assert!(c.end - c.start + 64 <= 65535 * 4);
            assert_eq!(c.start, c.y as usize * 3840 * 4);
            next = c.end;
        }
        assert_eq!(next as u64, p.expected_bytes());
        assert!(p.chunk(p.chunk_count()).is_none());
        assert!(matches!(
            PutImagePlan::new(e, 65535, 1),
            Err(Error::BufferLength { .. })
        ));
        assert_eq!(
            PutImagePlan::new(e, 3840, e.pixels() * 4),
            Err(Error::RequestLimit)
        );
    }
}
