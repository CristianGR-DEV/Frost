//! Scale only on the way to the X11 upload buffer. The interpolator always
//! receives the unscaled RGB frames. No output-sized intermediate allocation.
use crate::Resolution;

mod vertical;
pub(crate) mod memory;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Native,
    Nearest,
    Integer,
    Bilinear,
    Lanczos3,
    Scale2x,
}
impl std::fmt::Display for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Native => "Sin ampliación",
            Self::Nearest => "Vecino cercano",
            Self::Integer => "Entero",
            Self::Bilinear => "Bilineal",
            Self::Lanczos3 => "Lanczos3 (CPU)",
            Self::Scale2x => "Scale2x (CPU)",
        })
    }
}

/// Attached processing size; never scale up before interpolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingSize {
    Native,
    Height(u16),
    Percent(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub input: Resolution,
    pub output: Resolution,
    filter: Filter,
    processing: Option<ProcessingSize>,
}
impl Plan {
    pub fn fit_window(self, input: Resolution, output: Resolution) -> Self {
        if input == output {
            return Self::native(input);
        }
        let integer = input.width != 0
            && input.height != 0
            && output.width % input.width == 0
            && output.height % input.height == 0
            && output.width / input.width == output.height / input.height;
        Self {
            input,
            output,
            processing: None,
            filter: match self.filter {
                Filter::Nearest => Filter::Nearest,
                Filter::Integer if integer => Filter::Integer,
                Filter::Integer => Filter::Nearest,
                Filter::Lanczos3 => Filter::Lanczos3,
                // The Scaler rejects non-exact doubling rather than quietly
                // applying another filter under the Scale2x name.
                Filter::Scale2x => Filter::Scale2x,
                _ => Filter::Bilinear,
            },
        }
    }

    /// Actual selected kernel for this geometry, including any native/nearest fallback.
    pub fn effective_filter(self) -> Filter {
        self.filter
    }

    /// Attached-window request: the real source geometry is resolved later.
    /// No Demo ceiling or requested quarter factor may erase this filter.
    pub fn window_request(input: Resolution, filter: Filter) -> Self {
        Self {
            input,
            output: input,
            filter,
            processing: None,
        }
    }

    /// Attached-only request, resolved against the selected window geometry.
    /// Input/output placeholders do not represent captured or rendered pixels.
    pub fn window_processing(size: ProcessingSize, filter: Filter) -> Self {
        Self {
            input: Resolution::FHD,
            output: Resolution::FHD,
            filter,
            processing: Some(size),
        }
    }

    /// Processing geometry and output geometry are independent. Legacy plans
    /// retain a width/height bounding box; explicit Height limits only height.
    pub fn resolve_window(self, source: Resolution) -> Result<Self, String> {
        if source.width == 0 || source.height == 0 {
            return Err("Ventana sin tamaño válido".into());
        }
        #[cfg(not(feature = "large-output-experimental"))]
        {
            let limit = Scaler::CLIENT_LIMIT;
            if source.width > limit.width || source.height > limit.height {
                return Err(format!("Ventana fuera del límite de {limit}"));
            }
        }
        let input = match self.processing {
            Some(ProcessingSize::Native) => source,
            Some(ProcessingSize::Percent(percent)) => {
                if !(1..=100).contains(&percent) {
                    return Err("Porcentaje de resolución no válido".into());
                }
                let scaled = |dim: u16| {
                    ((u32::from(dim) * u32::from(percent) + 50) / 100).clamp(1, u32::from(dim))
                        as u16
                };
                Resolution {
                    width: scaled(source.width),
                    height: scaled(source.height),
                }
            }
            Some(ProcessingSize::Height(0)) => return Err("Altura no válida".into()),
            Some(ProcessingSize::Height(height)) => {
                let h = height.min(source.height);
                let w = ((u32::from(source.width) * u32::from(h) + u32::from(source.height) / 2)
                    / u32::from(source.height))
                .clamp(1, u32::from(source.width)) as u16;
                Resolution {
                    width: w,
                    height: h,
                }
            }
            None => {
                let scale = (self.input.width as f64 / source.width as f64)
                    .min(self.input.height as f64 / source.height as f64)
                    .min(1.);
                Resolution {
                    width: (source.width as f64 * scale).round().max(1.) as u16,
                    height: (source.height as f64 * scale).round().max(1.) as u16,
                }
            }
        };
        Ok(self.fit_window(input, source))
    }

    fn validate_scale2x(self) -> Result<(), String> {
        if self.filter == Filter::Scale2x
            && (u32::from(self.input.width) * 2 != u32::from(self.output.width)
                || u32::from(self.input.height) * 2 != u32::from(self.output.height))
        {
            return Err("Scale2x requiere ampliar exactamente al doble ambos ejes".into());
        }
        Ok(())
    }

    /// Staged transport: monitor is the active X11 framebuffer extent, not
    /// assumed EDID native pixels. The selected client must fit within it.
    /// Memory budget derives from live available memory; optical backend
    /// capacity is separate and never silently changes requested processing.
    #[cfg(feature = "large-output-experimental")]
    pub fn validate_transport(
        self,
        monitor: Resolution,
        fg: bool,
        memory_bytes: u64,
    ) -> Result<(), String> {
        self.transport_budget(monitor, fg.then_some(3), memory_bytes).map(|_| ())
    }

    /// The actual synchronous cadence mode supplies its maximum batch size.
    /// No cadence queue is allocated for None (scaling-only or immediate X2).
    #[cfg(feature = "large-output-experimental")]
    pub(crate) fn transport_budget(
        self,
        monitor: Resolution,
        batch_slots: Option<u32>,
        memory_bytes: u64,
    ) -> Result<Option<memory::QueueBudget>, String> {
        use frost_vulkan_interop::geometry::{AttachedPlan, Extent, Generation, TransportLimits};
        self.validate_scale2x()?;
        let extent = |r: Resolution| Extent::new(r.width.into(), r.height.into());
        let limits = TransportLimits::for_monitor(extent(monitor), memory_bytes / 24)
            .map_err(|e| format!("Capacidad de salida: {e:?}"))?;
        let actual = AttachedPlan::from_extents(
            extent(self.output), extent(self.input), Generation::Off, limits,
        ).map_err(|e| format!("Resolución no disponible: {e:?}"))?;
        let spatial = matches!(self.filter, Filter::Lanczos3 | Filter::Scale2x);
        // Existing conservative readback/SHM and X upload/server payloads.
        // Include scaler's actual table/row estimates and sample_x offsets.
        let fixed = actual.cpu_payload_bytes(2, 4, 0, spatial)
            .map_err(|e| format!("Memoria de transporte: {e:?}"))?;
        let aux = if spatial {
            use frost_render::scaling::{Filter as Kernel, Layout, Plan as Cpu};
            let kernel = if self.filter == Filter::Lanczos3 { Kernel::Lanczos3 } else { Kernel::Scale2x };
            Cpu::estimate(
                (self.input.width.into(), self.input.height.into()),
                (self.output.width.into(), self.output.height.into()),
                kernel, Layout::Stretch, 0.,
            ).map_err(|e| format!("Escalado: {e:?}"))?.auxiliary_bytes as u64
        } else {
            let axes = if self.filter == Filter::Native { 0 } else {
                (u64::from(self.output.width)+u64::from(self.output.height)) * std::mem::size_of::<Tap>() as u64
            };
            let rows = if self.filter == Filter::Bilinear { 16 * u64::from(self.output.width) } else { 0 };
            axes.checked_add(rows).ok_or("Desbordamiento de memoria de escalado")?
        };
        let sample_x = u64::from(self.input.width)*std::mem::size_of::<usize>() as u64;
        let base = fixed.checked_add(aux).and_then(|b| b.checked_add(sample_x))
            .ok_or("Desbordamiento de memoria de transporte")?;
        let remaining = memory_bytes.checked_sub(base)
            .ok_or("Memoria insuficiente para captura y salida")?;
        if let Some(slots) = batch_slots {
            return memory::QueueBudget::select(actual.processing_rgb_bytes, slots, Some(remaining))
                .map(Some).map_err(|e| e.to_string());
        }
        // Two source buffers, one possible immediate output, one spare.
        let immediate = actual.processing_rgb_bytes.checked_mul(4)
            .ok_or("Desbordamiento de memoria de fotogramas")?;
        if immediate > remaining {
            return Err("Memoria insuficiente para esta resolución".into());
        }
        Ok(None)
    }

    pub fn native(input: Resolution) -> Self {
        Self {
            input,
            output: input,
            filter: Filter::Native,
            processing: None,
        }
    }
    pub fn limit(input: Resolution) -> u8 {
        if input.width == 0 || input.height == 0 {
            return 4;
        }
        (Resolution::FHD.width * 4 / input.width)
            .min(Resolution::FHD.height * 4 / input.height)
            .clamp(4, 12) as u8
    }
    /// Factor is in quarters. Fall back to the original dimensions if the
    /// requested enlargement is not exact, valid and within the output budget.
    pub fn new(input: Resolution, filter: Filter, quarters: u8) -> Self {
        // Preserve the request for attached-window geometry; Demo will reject
        // a Scale2x plan that cannot perform an exact twofold enlargement.
        if matches!(filter, Filter::Scale2x | Filter::Lanczos3)
            && (quarters <= 4
                || quarters > Self::limit(input)
                || (filter == Filter::Scale2x && quarters != 8))
        {
            return Self {
                input,
                output: input,
                filter,
                processing: None,
            };
        }
        if filter == Filter::Native
            || quarters <= 4
            || quarters > Self::limit(input)
            || (filter == Filter::Integer && !quarters.is_multiple_of(4))
        {
            return Self::native(input);
        }
        let w = input.width * u16::from(quarters);
        let h = input.height * u16::from(quarters);
        if !w.is_multiple_of(4) || !h.is_multiple_of(4) {
            return Self::native(input);
        }
        Self {
            input,
            output: Resolution {
                width: w / 4,
                height: h / 4,
            },
            filter,
            processing: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Tap {
    first: usize,
    second: usize,
    weight: u32,
}
fn taps(input: u16, output: u16, linear: bool) -> Vec<Tap> {
    let n = usize::from(input);
    let d = 2 * usize::from(output);
    (0..usize::from(output))
        .map(|x| {
            // Pixel centers with edge replication. Linear weights are Q8.
            let center = (2 * x + 1) * n;
            if !linear {
                return Tap {
                    first: center / d,
                    second: 0,
                    weight: 0,
                };
            }
            let pos = center.saturating_sub(d / 2);
            let first = pos / d;
            Tap {
                first,
                second: (first + 1).min(n - 1),
                weight: (((pos % d) * 256 + d / 2) / d) as u32,
            }
        })
        .collect()
}

/// Optional RGB processing for the attached window. Scale2x is opt-in and
/// only valid for a true doubling on both axes. Resize falls back to bilinear.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Spatial {
    #[default]
    Profile,
    Bilinear,
    Scale2x,
}

pub(crate) fn zeroed_vec<T: Clone>(count: usize, value: T) -> Result<Vec<T>, String> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(count)
        .map_err(|_| "No se pudo reservar memoria de escalado/captura".to_owned())?;
    buffer.resize(count, value);
    Ok(buffer)
}

enum SpatialKernel {
    Direct(frost_render::scaling::Plan),
    Buffered(frost_render::scaling::Plan, Vec<u8>),
}

impl SpatialKernel {
    fn new(cpu: frost_render::scaling::Plan, direct: bool, output: Resolution) -> Result<Self, String> {
        if direct {
            Ok(Self::Direct(cpu))
        } else {
            Ok(Self::Buffered(cpu, zeroed_vec(3 * output.pixels(), 0u8)?))
        }
    }
}

pub struct Scaler {
    spatial: Option<SpatialKernel>,
    pub plan: Plan,
    x: Vec<Tap>,
    y: Vec<Tap>,
    rows: [Vec<u16>; 2],
}
impl Scaler {
    pub fn new(plan: Plan) -> Result<Self, String> {
        Self::bounded(plan, Resolution::FHD)
    }
    // Only the attached overlay can use a QHD destination. Internal compute
    // resolution and Demo budgets are independent of this upload limit.
    pub const CLIENT_LIMIT: Resolution = Resolution {
        width: 2560,
        height: 1440,
    };
    pub fn attached(plan: Plan) -> Result<Self, String> {
        #[cfg(feature = "large-output-experimental")]
        {
            Self::bounded(
                plan,
                Resolution {
                    width: u16::MAX,
                    height: i16::MAX as u16 + 1,
                },
            )
        }
        #[cfg(not(feature = "large-output-experimental"))]
        {
            Self::bounded(plan, Self::CLIENT_LIMIT)
        }
    }
    fn bounded(plan: Plan, limit: Resolution) -> Result<Self, String> {
        let res = plan.output;
        if res.width == 0 || res.height == 0 || res.width > limit.width || res.height > limit.height
        {
            return Err(format!("Salida fuera del límite de {limit}"));
        }
        let mut plan = plan;
        plan.validate_scale2x()?;
        if plan.input == plan.output {
            plan.filter = Filter::Native;
        }
        let spatial = if matches!(plan.filter, Filter::Lanczos3 | Filter::Scale2x) {
            use frost_render::scaling::{Filter as Kernel, Layout, Plan as Cpu};
            let filter = if plan.filter == Filter::Lanczos3 {
                Kernel::Lanczos3
            } else {
                Kernel::Scale2x
            };
            let cpu = Cpu::new(
                (plan.input.width.into(), plan.input.height.into()),
                (res.width.into(), res.height.into()),
                filter,
                Layout::Stretch,
                0.,
            )
            .map_err(|e| format!("Escalado: {e:?}"))?;
            Some(SpatialKernel::new(cpu, filter == Kernel::Scale2x, res)?)
        } else {
            None
        };
        let linear = plan.filter == Filter::Bilinear;
        let (x, y) = if plan.filter == Filter::Native || spatial.is_some() {
            (Vec::new(), Vec::new())
        } else {
            (
                taps(plan.input.width, res.width, linear),
                taps(plan.input.height, res.height, linear),
            )
        };
        let row = if linear { res.width as usize * 4 } else { 0 };
        Ok(Self {
            spatial,
            plan,
            x,
            y,
            rows: [zeroed_vec(row, 0u16)?, zeroed_vec(row, 0u16)?],
        })
    }
    pub fn set_spatial(&mut self, mode: Spatial) -> Result<(), String> {
        use frost_render::scaling::{Filter as Kernel, Layout, Plan as Cpu};
        let (i, o) = (self.plan.input, self.plan.output);
        let restore = mode == Spatial::Profile && self.plan.filter == Filter::Scale2x;
        if (mode == Spatial::Profile && !restore) || i == o {
            self.spatial = None;
            return Ok(());
        }
        let double = i.width.checked_mul(2) == Some(o.width)
            && i.height.checked_mul(2) == Some(o.height);
        let filter = if restore || (mode == Spatial::Scale2x && double) {
            Kernel::Scale2x
        } else {
            Kernel::Bilinear
        };
        let plan = Cpu::new(
            (i.width as usize, i.height as usize),
            (o.width as usize, o.height as usize),
            filter,
            Layout::Stretch,
            0.,
        )
        .map_err(|e| format!("Escalado: {e:?}"))?;
        self.spatial = Some(SpatialKernel::new(plan, filter == Kernel::Scale2x, o)?);
        Ok(())
    }
    pub fn write(&mut self, rgb: &[u8], bgrx: &mut [u8]) -> Result<(), String> {
        if self.plan.input.pixels().checked_mul(3) != Some(rgb.len())
            || self.plan.output.pixels().checked_mul(4) != Some(bgrx.len())
        {
            return Err("Tamaño incorrecto al preparar la salida".into());
        }
        let is_scaled = self.spatial.is_some();
        let rgb = match &mut self.spatial {
            Some(SpatialKernel::Direct(cpu)) => {
                return cpu.scale2x_bgrx(rgb, bgrx).map_err(|e| format!("Escalado: {e:?}"));
            }
            Some(SpatialKernel::Buffered(cpu, pixels)) => {
                cpu.render(rgb, pixels).map_err(|e| format!("Escalado: {e:?}"))?;
                pixels.as_slice()
            }
            None => rgb,
        };
        let input = rgb.as_chunks::<3>().0;
        let out = bgrx.as_chunks_mut::<4>().0;
        if is_scaled || self.plan.filter == Filter::Native {
            for (&[r, g, b], dst) in input.iter().zip(out) {
                *dst = [b, g, r, 0];
            }
            return Ok(());
        }
        let stride = self.plan.input.width as usize;
        let width = self.x.len();
        if self.plan.filter == Filter::Bilinear {
            // Two adjacent Q8 scanlines are enough. Keep all fractional bits
            // until the final vertical blend so this is a single Q16 rounding.
            let mut cached = [None; 2];
            for (dst, y) in bgrx.chunks_exact_mut(width * 4).zip(&self.y) {
                for index in [y.first, y.second] {
                    let slot = index % 2;
                    if cached[slot] == Some(index) {
                        continue;
                    }
                    let src = &input[index * stride..][..stride];
                    for (dst, x) in self.rows[slot]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(&self.x)
                    {
                        let a = src[x.first];
                        let b = src[x.second];
                        let blend = |i: usize| {
                            (u32::from(a[i]) * (256 - x.weight) + u32::from(b[i]) * x.weight) as u16
                        };
                        *dst = [blend(2), blend(1), blend(0), 0];
                    }
                    cached[slot] = Some(index);
                }
                let top = &self.rows[y.first % 2];
                let bottom = &self.rows[y.second % 2];
                vertical::blend(top, bottom, dst, y.weight);
            }
            return Ok(());
        }
        let mut last_row = None;
        for (row, y) in self.y.iter().enumerate() {
            let start = row * width;
            if last_row == Some(y.first) {
                out.copy_within(start - width..start, start);
                continue;
            }
            last_row = Some(y.first);
            let dst = &mut out[start..start + width];
            let top = &input[y.first * stride..][..stride];
            for (px, x) in dst.iter_mut().zip(&self.x) {
                let [r, g, b] = top[x.first];
                *px = [b, g, r, 0];
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SMALL: Resolution = Resolution {
        width: 2,
        height: 2,
    };
    const COLORS: [u8; 12] = [0, 0, 0, 240, 0, 0, 0, 240, 0, 240, 240, 240];
    fn resize(filter: Filter, q: u8) -> Vec<[u8; 4]> {
        let plan = Plan::new(SMALL, filter, q);
        let mut output = vec![0; plan.output.pixels() * 4];
        Scaler::new(plan)
            .unwrap()
            .write(&COLORS, &mut output)
            .unwrap();
        output.as_chunks::<4>().0.to_vec()
    }
    fn scale2x_inputs(w: u16, h: u16) -> (Scaler, Vec<u8>) {
        let input = Resolution { width: w, height: h };
        let plan = Plan::new(input, Filter::Scale2x, 8);
        let s = Scaler::attached(plan).unwrap();
        let mut seed = 1234567u32;
        let rgb = (0..input.pixels()).flat_map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let k = (seed >> 30) as u8;
            [k * 33, 255 - k, k * 7]
        }).collect();
        (s, rgb)
    }

    fn reference_bgrx(cpu: &mut frost_render::scaling::Plan, src: &[u8], tmp: &mut [u8],
                      dst: &mut [u8]) {
        cpu.render(src, tmp).unwrap();
        for (&[r, g, b], pixel) in tmp.as_chunks::<3>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
            *pixel = [b, g, r, 0];
        }
    }

    #[test]
    fn scale2x_direct_parity() {
        for (w, h) in [(1, 1), (1, 7), (9, 1), (3, 3), (5, 7), (17, 13), (321, 179)] {
            let (mut scaler, mut src) = scale2x_inputs(w, h);
            let mut tmp = vec![0; scaler.plan.output.pixels() * 3];
            let mut expected = vec![0; scaler.plan.output.pixels() * 4];
            let mut actual = vec![0xff; expected.len()];
            for _ in 0..3 {
                let Some(SpatialKernel::Direct(cpu)) = &mut scaler.spatial else { panic!("expected direct Scale2x") };
                reference_bgrx(cpu, &src, &mut tmp, &mut expected);
                scaler.write(&src, &mut actual).unwrap();
                assert_eq!(expected, actual, "{w}x{h}");
                src.reverse();
            }
            scaler.set_spatial(Spatial::Bilinear).unwrap();
            scaler.set_spatial(Spatial::Profile).unwrap();
            let mut guarded = vec![0xa5; actual.len() + 2];
            src.reverse();
            scaler.write(&src, &mut guarded[1..=actual.len()]).unwrap();
            assert_eq!(&guarded[1..=actual.len()], expected.as_slice());
            assert_eq!((guarded[0], guarded[actual.len() + 1]), (0xa5, 0xa5));
            let saved = guarded.clone();
            assert!(scaler.write(&src, &mut guarded).is_err());
            assert_eq!(saved, guarded);
            assert!(scaler.write(&src[1..], &mut actual).is_err());
            assert!(scaler.write(&src, &mut actual[1..]).is_err());
        }
    }

    #[test]
    #[ignore = "manual Scale2x CPU kernel comparison, no presentation"]
    fn scale2x_direct_cost() {
        use std::{hint::black_box, time::Instant};
        for (w, h) in [(321, 179), (640, 360), (960, 540)] {
            let (mut scaler, src) = scale2x_inputs(w, h);
            let mut tmp = vec![0; scaler.plan.output.pixels() * 3];
            let mut dst = vec![0; scaler.plan.output.pixels() * 4];
            let mut times = [[0u128; 31]; 2];
            for i in 0..36 {
                for k in [i % 2, 1 - i % 2] {
                    let start = Instant::now();
                    if k == 0 {
                        let Some(SpatialKernel::Direct(cpu)) = &mut scaler.spatial else { panic!("expected direct Scale2x") };
                        reference_bgrx(cpu, black_box(&src), &mut tmp, black_box(&mut dst));
                    } else {
                        scaler.write(black_box(&src), black_box(&mut dst)).unwrap();
                    }
                    black_box(&dst);
                    if i >= 5 {
                        times[k][i - 5] = start.elapsed().as_nanos();
                    }
                }
            }
            for (label, mut ns) in ["rgb_then_bgrx", "direct"].into_iter().zip(times) {
                ns.sort_unstable();
                println!("Scale2x {w}x{h} {label} n=31 p50_ns={} p95_ns={}", ns[15], ns[29]);
            }
        }
    }

    #[test]
    fn spatial_scale2x_and_resize() {
        let input = Resolution {
            width: 3,
            height: 3,
        };
        let mut src = [0; 27];
        src[3..6].fill(255);
        src[9..12].fill(255);
        for n in [6, 7] {
            let output = Resolution {
                width: n,
                height: n,
            };
            let mut s = Scaler::attached(Plan::native(input).fit_window(input, output)).unwrap();
            let mut a = vec![0; 4 * output.pixels()];
            s.set_spatial(Spatial::Scale2x).unwrap();
            s.write(&src, &mut a).unwrap();
            let mut b = a.clone();
            s.set_spatial(Spatial::Bilinear).unwrap();
            s.write(&src, &mut b).unwrap();
            if n == 6 {
                assert_ne!(a, b);
                assert!(a.iter().all(|&x| x == 0 || x == 255));
            } else {
                assert_eq!(a, b);
            }
        }
    }

    #[test]
    fn advanced_filters_are_geometry_checked_and_use_real_kernels() {
        use frost_render::scaling::{Filter as Kernel, Layout, Plan as Cpu};
        let input = Resolution {
            width: 3,
            height: 3,
        };
        let output = Resolution {
            width: 6,
            height: 6,
        };
        let src: Vec<u8> = (0..27).map(|i| (i * 31) as u8).collect();
        for (f, kernel) in [
            (Filter::Scale2x, Kernel::Scale2x),
            (Filter::Lanczos3, Kernel::Lanczos3),
        ] {
            let plan = Plan::new(input, f, 8).fit_window(input, output);
            let mut scaler = Scaler::attached(plan).unwrap();
            assert_eq!(scaler.plan.effective_filter(), f);
            let mut bgrx = vec![0; 4 * output.pixels()];
            scaler.write(&src, &mut bgrx).unwrap();
            let mut rgb = vec![0; 3 * output.pixels()];
            Cpu::new((3, 3), (6, 6), kernel, Layout::Stretch, 0.)
                .unwrap()
                .render(&src, &mut rgb)
                .unwrap();
            assert!(bgrx
                .chunks_exact(4)
                .zip(rgb.chunks_exact(3))
                .all(|(a, b)| a == [b[2], b[1], b[0], 0]));
        }
        let wrong = Resolution {
            width: 7,
            height: 6,
        };
        assert!(
            Scaler::attached(Plan::new(input, Filter::Scale2x, 8).fit_window(input, wrong))
                .is_err()
        );
        assert_eq!(
            Plan::new(input, Filter::Integer, 8)
                .fit_window(input, output)
                .effective_filter(),
            Filter::Integer
        );
        assert_eq!(
            Plan::new(input, Filter::Integer, 8)
                .fit_window(input, wrong)
                .effective_filter(),
            Filter::Nearest
        );
    }
    #[test]
    fn attached_processing_preserves_source_geometry_and_never_upsamples_input() {
        let qhd = Scaler::CLIENT_LIMIT;
        let resolve = |size, src| {
            Plan::window_processing(size, Filter::Bilinear)
                .resolve_window(src)
                .unwrap()
        };
        let p = resolve(ProcessingSize::Native, qhd);
        assert_eq!(
            (p.input, p.output, p.effective_filter()),
            (qhd, qhd, Filter::Native)
        );
        for (height, expected) in [
            (360, Resolution::SD),
            (720, Resolution::HD),
            (1080, Resolution::FHD),
            (1440, qhd),
        ] {
            let p = resolve(ProcessingSize::Height(height), qhd);
            assert_eq!(p.input, expected);
            assert_eq!(p.output, qhd);
            assert!(Scaler::attached(p).is_ok());
        }
        for (percent, expected) in [
            (100, qhd),
            (
                85,
                Resolution {
                    width: 2176,
                    height: 1224,
                },
            ),
            (75, Resolution::FHD),
            (
                67,
                Resolution {
                    width: 1715,
                    height: 965,
                },
            ),
            (50, Resolution::HD),
        ] {
            let p = resolve(ProcessingSize::Percent(percent), qhd);
            assert_eq!(p.input, expected);
            assert_eq!(p.output, qhd);
        }
        let window = Resolution {
            width: 1280,
            height: 800,
        };
        let p = resolve(ProcessingSize::Percent(75), window);
        assert_eq!(
            p.input,
            Resolution {
                width: 960,
                height: 600
            }
        );
        assert_eq!(p.output, window);
        assert!(
            Plan::window_processing(ProcessingSize::Percent(0), Filter::Bilinear)
                .resolve_window(qhd)
                .is_err()
        );
        assert!(
            Plan::window_processing(ProcessingSize::Percent(101), Filter::Bilinear)
                .resolve_window(qhd)
                .is_err()
        );
        let small = Resolution {
            width: 800,
            height: 600,
        };
        assert_eq!(resolve(ProcessingSize::Height(1440), small).input, small);
        let four_three = Resolution {
            width: 1600,
            height: 1200,
        };
        assert_eq!(
            resolve(ProcessingSize::Height(1080), four_three).input,
            Resolution {
                width: 1440,
                height: 1080
            }
        );
        let wide = Resolution {
            width: 2560,
            height: 1080,
        };
        assert_eq!(
            resolve(ProcessingSize::Height(720), wide).input,
            Resolution {
                width: 1707,
                height: 720
            }
        );
        let legacy = Plan::window_request(Resolution::HD, Filter::Bilinear)
            .resolve_window(wide)
            .unwrap();
        assert_eq!(
            legacy.input,
            Resolution {
                width: 1280,
                height: 540
            }
        );
        #[cfg(not(feature = "large-output-experimental"))]
        assert!(
            Plan::window_processing(ProcessingSize::Native, Filter::Native)
                .resolve_window(Resolution {
                    width: 3840,
                    height: 2160
                })
                .is_err()
        );
    }

    #[cfg(feature = "large-output-experimental")]
    #[test]
    fn dynamic_monitor_limits_and_optical_capability_are_separate() {
        let qhd = Scaler::CLIENT_LIMIT;
        let uhd = Resolution {
            width: 3840,
            height: 2160,
        };
        let eightk = Resolution {
            width: 7680,
            height: 4320,
        };
        let mem = 4 * 1024 * 1024 * 1024;
        for monitor in [qhd, uhd, eightk] {
            let native = Plan::window_processing(ProcessingSize::Native, Filter::Native)
                .resolve_window(monitor)
                .unwrap();
            assert_eq!(native.input, monitor);
            assert!(native.validate_transport(monitor, false, mem).is_ok());
            assert!(native.validate_transport(monitor, true, mem).is_ok());
        }
        let half = Plan::window_processing(ProcessingSize::Percent(50), Filter::Bilinear)
            .resolve_window(uhd)
            .unwrap();
        assert_eq!((half.input, half.output), (Resolution::FHD, uhd));
        assert!(half.validate_transport(uhd, true, mem).is_ok());
        assert!(half.validate_transport(qhd, true, mem).is_err());
        assert!(half.validate_transport(uhd, true, 8 * 1024 * 1024).is_err());
        let low = Plan::window_processing(ProcessingSize::Percent(33), Filter::Bilinear)
            .resolve_window(eightk)
            .unwrap();
        assert!(low.validate_transport(eightk, true, mem).is_ok());
    }
    #[test]
    fn qhd_only_for_attached_output() {
        let fit = |width, height| {
            Plan::native(Resolution::HD).fit_window(Resolution::HD, Resolution { width, height })
        };
        assert!(Scaler::new(fit(2560, 1440)).is_err());
        assert!(Scaler::attached(fit(2560, 1440)).is_ok());
        #[cfg(not(feature = "large-output-experimental"))]
        {
            assert!(Scaler::attached(fit(2561, 1440)).is_err());
            assert!(Scaler::attached(fit(2560, 1441)).is_err());
        }
    }

    #[test]
    fn native_and_bounds() {
        let mut native = Scaler::new(Plan::native(SMALL)).unwrap();
        assert!(
            native.x.is_empty() && native.y.is_empty() && native.rows.iter().all(Vec::is_empty)
        );
        assert_eq!(
            resize(Filter::Native, 8),
            [
                [0, 0, 0, 0],
                [0, 0, 240, 0],
                [0, 240, 0, 0],
                [240, 240, 240, 0]
            ]
        );
        assert!(native.write(&[0; 11], &mut [0; 16]).is_err());
        assert!(native.write(&COLORS, &mut [0; 15]).is_err());
        for q in [0, 1, 4, 7, 8, 255] {
            assert_eq!(
                Plan::new(Resolution::HD, Filter::Bilinear, q),
                Plan::native(Resolution::HD)
            );
        }
        assert_eq!(
            Plan::new(Resolution::SD, Filter::Integer, 6),
            Plan::native(Resolution::SD)
        );
        assert!(Scaler::new(Plan::native(Resolution {
            width: 1921,
            height: 1080
        }))
        .is_err());
        for input in [Resolution::SD, Resolution::HD] {
            let max = Plan::limit(input);
            assert_eq!(
                Plan::new(input, Filter::Bilinear, max).output,
                Resolution::FHD
            );
            for q in 4..=max {
                let target = Plan::new(input, Filter::Nearest, q).output;
                assert_eq!(target.width * 9, target.height * 16);
                assert!(target.pixels() * 4 <= 8_294_400);
            }
        }
    }
    #[test]
    fn nearest_and_integer_replicate_exact_blocks() {
        for n in [2, 3] {
            let enlarged = resize(Filter::Integer, 4 * n);
            assert_eq!(enlarged, resize(Filter::Nearest, 4 * n));
            let original = resize(Filter::Native, 4);
            let n = n as usize;
            for y in 0..2 * n {
                for x in 0..2 * n {
                    assert_eq!(enlarged[y * 2 * n + x], original[y / n * 2 + x / n]);
                }
            }
        }
        let fractional = resize(Filter::Nearest, 6);
        assert_eq!(fractional.len(), 9);
        assert_eq!(fractional[1], [0, 0, 240, 0]);
        assert_eq!(fractional[4], [240, 240, 240, 0]);
    }
    #[test]
    fn bilinear_centers_edges_and_channels() {
        let pixels = resize(Filter::Bilinear, 6);
        assert_eq!(pixels.len(), 9);
        assert_eq!(pixels[0], [0; 4]);
        assert_eq!(pixels[1], [0, 0, 120, 0]);
        assert_eq!(pixels[3], [0, 120, 0, 0]);
        assert_eq!(pixels[4], [60, 120, 120, 0]);
        assert_eq!(pixels[8], [240, 240, 240, 0]);
        assert_eq!(resize(Filter::Bilinear, 8)[5], [15, 60, 60, 0]);
    }
    #[test]
    fn cpu_cost() {
        let rgb = crate::windows::pattern(Resolution::SD, 1);
        for filter in [
            Filter::Native,
            Filter::Nearest,
            Filter::Integer,
            Filter::Bilinear,
        ] {
            let mut scaler = Scaler::new(Plan::new(Resolution::SD, filter, 8)).unwrap();
            let mut out = vec![0; scaler.plan.output.pixels() * 4];
            let mut times = [0.; 5];
            for t in &mut times {
                let start = std::time::Instant::now();
                scaler
                    .write(std::hint::black_box(&rgb), std::hint::black_box(&mut out))
                    .unwrap();
                *t = start.elapsed().as_secs_f64() * 1000.;
            }
            times.sort_by(f64::total_cmp);
            println!(
                "{filter:?} 640x360 -> {}: {:.3} ms mediana CPU",
                scaler.plan.output, times[2]
            );
        }
    }
    #[test]
    fn bilinear_matches_float_reference_within_one_level() {
        let input = Resolution {
            width: 12,
            height: 8,
        };
        for q in 5..=12 {
            let plan = Plan::new(input, Filter::Bilinear, q);
            let mut scaler = Scaler::new(plan).unwrap();
            let mut out = vec![0; 4 * plan.output.pixels()];
            for phase in [0, 3] {
                let rgb = crate::windows::pattern(input, phase);
                scaler.write(&rgb, &mut out).unwrap();
                for (i, pixel) in out.as_chunks::<4>().0.iter().enumerate() {
                    let axis = |coord: usize, limit: u16| {
                        ((coord as f64 + 0.5) * 4. / q as f64 - 0.5).clamp(0., limit as f64 - 1.)
                    };
                    let stride = plan.output.width as usize;
                    let x = axis(i % stride, input.width);
                    let y = axis(i / stride, input.height);
                    let mix = |a: f64, b: f64, w: f64| a + (b - a) * w;
                    for c in 0..3 {
                        let read = |u: f64, v: f64| {
                            rgb[3 * (v as usize * input.width as usize + u as usize) + c] as f64
                        };
                        let row = |v| mix(read(x.floor(), v), read(x.ceil(), v), x.fract());
                        let expected = mix(row(y.floor()), row(y.ceil()), y.fract()).round() as u8;
                        assert!(pixel[2 - c].abs_diff(expected) <= 1);
                    }
                }
            }
        }
    }
}
