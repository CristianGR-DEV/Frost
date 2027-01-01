//! CPU RGB8 upscaling reference. Reuse a Plan and caller-owned output across frames.
//! Only packed RGB8 is supported. RGBA and transparency are unsupported.
//! Filters operate on encoded channels with clamped edges. Fixed-width kernels
//! permit reductions but do not low-pass for large downscales.

use std::mem::size_of;

/// Upper bound in source taps including a conservative five per sharpened pixel.
pub const MAX_TAPS: usize = 160_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    /// Q8 weights, one final rounding. At most one code value of error per
    /// channel before sharpening (each axis contributes at most 255/512).
    Bilinear,
    /// Experimental palette-preserving edge rule for exact 2x output.
    /// Use zero sharpness to preserve source colors.
    Scale2x,
    /// Clamp each channel to the local 2x2 range to suppress overshoot.
    Lanczos3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Preserve aspect ratio, centered with black bars.
    Fit,
    /// Preserve aspect ratio and crop centrally to cover the output.
    Fill,
    Stretch,
    /// Largest whole-number fit. Use Nearest and zero sharpness for exact pixels.
    Integer,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Dimensions,
    IntegerTooSmall,
    RequiresDoubleSize,
    Sharpness,
    WorkBudget,
    Length,
}

/// Visible destination rectangle (including neither bars nor cropped pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

struct Axis {
    indices: [usize; 6],
    weights: [f32; 6],
}

fn kernel(x: f64) -> f64 {
    let t = std::f64::consts::PI * x;
    if x == 0.0 {
        1.0
    } else if x.abs() >= 3.0 {
        0.0
    } else {
        (t.sin() / t) * ((t / 3.0).sin() / (t / 3.0))
    }
}

// Map destination pixel centers to source coordinates. Store byte offsets.
fn axis(
    src: usize,
    dst: usize,
    span: f64,
    stride: usize,
    filter: Filter,
) -> Result<Vec<Axis>, Limit> {
    let mut table = reserve(dst)?;
    for i in 0..dst {
        let p =
            ((i as f64 + 0.5) - dst as f64 / 2.0) * span / dst as f64 + (src as f64 - 1.0) / 2.0;
        let base = p.floor() as isize;
        let frac = p - base as f64;
        let mut a = Axis {
            indices: [0; 6],
            weights: [0.0; 6],
        };
        let offset = |k: isize| k.clamp(0, src as isize - 1) as usize * stride;
        match filter {
            Filter::Nearest | Filter::Scale2x => a.indices[0] = offset((p + 0.5).floor() as isize),
            Filter::Bilinear => {
                a.indices[0] = offset(base);
                a.indices[1] = offset(base + 1);
                a.weights[0] = (1.0 - frac) as f32;
                a.weights[1] = frac as f32;
            }
            Filter::Lanczos3 => {
                for k in 0..6 {
                    a.indices[k] = offset(base + k as isize - 2);
                    a.weights[k] = kernel(k as f64 - 2.0 - frac) as f32;
                }
                let sum: f32 = a.weights.iter().sum();
                for w in &mut a.weights {
                    *w /= sum;
                }
            }
        }
        table.push(a);
    }
    Ok(table)
}

struct LinearTap<T = u16> {
    left: T,
    right: T,
    fraction: u16,
}

pub struct Plan {
    linear: Vec<LinearTap>,
    wide: Vec<LinearTap<usize>>,
    cache: [Vec<u16>; 2],
    source_stride: usize,
    input_len: usize,
    output_len: usize,
    stride: usize,
    rect: Rect,
    filter: Filter,
    xs: Vec<Axis>,
    ys: Vec<Axis>,
    sharpness: f32,
    previous: Vec<u8>,
    padded: Vec<u8>,
    spare_taps: usize,
    // One source-width row. Empty for nearest and horizontal reductions.
    vertical: Vec<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offsets {
    Unused,
    Compact,
    Wide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    pub viewport: Rect,
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub auxiliary_bytes: usize,
    pub total_bytes: usize,
    pub active_taps: usize,
    pub work: usize,
    /// Production clears the entire destination whenever bars are present.
    pub clear_bytes: usize,
    pub offsets: Offsets,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Limit {
    Memory,
    Work,
    Allocation,
    Invalid(Error),
}

/// Per-frame logical limits. Includes caller buffers, excludes allocator overhead.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub bytes: usize,
    pub work: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: 128 * 1024 * 1024,
            work: MAX_TAPS,
        }
    }
}

impl Cost {
    /// One work unit per tap or cleared RGB pixel. No implied FPS.
    pub fn check(&self, budget: Budget) -> Result<(), Limit> {
        if self.total_bytes > budget.bytes {
            return Err(Limit::Memory);
        }
        if self.work > budget.work {
            return Err(Limit::Work);
        }
        Ok(())
    }
}

fn product(a: usize, b: usize) -> Result<usize, Error> {
    a.checked_mul(b).ok_or(Error::Dimensions)
}

fn sum(a: usize, b: usize) -> Result<usize, Error> {
    a.checked_add(b).ok_or(Error::Dimensions)
}

fn allocation(count: usize, bytes: usize) -> Result<usize, Error> {
    product(count, bytes).and_then(|n| {
        if n > isize::MAX as usize {
            Err(Error::Dimensions)
        } else {
            Ok(n)
        }
    })
}

impl Plan {
    /// Pure arithmetic. Byte counts are logical payloads excluding allocator
    /// overhead, stack metadata and driver memory. No CPU capability check.
    pub fn estimate(
        input: (usize, usize),
        output: (usize, usize),
        filter: Filter,
        layout: Layout,
        sharpness: f32,
    ) -> Result<Cost, Error> {
        let (w, h) = input;
        let (ow, oh) = output;
        if [w, h, ow, oh].contains(&0) {
            return Err(Error::Dimensions);
        }
        if !(0.0..=1.0).contains(&sharpness) {
            return Err(Error::Sharpness);
        }
        let input_bytes = allocation(product(w, h)?, 3)?;
        let output_bytes = allocation(product(ow, oh)?, 3)?;
        // Products of two usize values fit u128 on 32/64-bit targets.
        let a = ow as u128 * h as u128;
        let b = oh as u128 * w as u128;
        let rounded = |n: u128, d: usize| {
            let v = n.checked_add(d as u128 / 2).ok_or(Error::Dimensions)? / d as u128;
            usize::try_from(v.max(1)).map_err(|_| Error::Dimensions)
        };
        let (width, height) = match layout {
            Layout::Fit if a <= b => (ow, rounded(a, w)?),
            Layout::Fit => (rounded(b, h)?, oh),
            Layout::Integer => {
                let k = (ow / w).min(oh / h);
                if k == 0 {
                    return Err(Error::IntegerTooSmall);
                }
                (product(w, k)?, product(h, k)?)
            }
            Layout::Stretch | Layout::Fill => output,
        };
        if filter == Filter::Scale2x && output != (product(w, 2)?, product(h, 2)?) {
            return Err(Error::RequiresDoubleSize);
        }
        let viewport = Rect {
            x: ow.checked_sub(width).ok_or(Error::Dimensions)? / 2,
            y: oh.checked_sub(height).ok_or(Error::Dimensions)? / 2,
            width,
            height,
        };
        let taps = match filter {
            Filter::Nearest => 1,
            Filter::Bilinear => 4,
            Filter::Lanczos3 => 36,
            Filter::Scale2x => 5,
        } + if sharpness > 0.0 { 5 } else { 0 };
        let active_taps = product(product(width, height)?, taps)?;
        // All table payloads use the actual element sizes on this platform.
        let axis = size_of::<Axis>();
        let mut aux = sum(allocation(width, axis)?, allocation(height, axis)?)?;
        let row = product(width, 3)?;
        let mut offsets = Offsets::Unused;
        if filter == Filter::Bilinear {
            // Conservative even for Fill: allow addressing every source pixel.
            let compact = product(w - 1, 3)? <= u16::MAX as usize;
            offsets = if compact {
                Offsets::Compact
            } else {
                Offsets::Wide
            };
            let tap = if compact {
                size_of::<LinearTap>()
            } else {
                size_of::<LinearTap<usize>>()
            };
            aux = sum(aux, allocation(width, tap)?)?;
            aux = sum(aux, product(2, allocation(row, size_of::<u16>())?)?)?;
        } else if filter == Filter::Lanczos3 && w <= width {
            aux = sum(aux, allocation(product(w, 3)?, size_of::<f32>())?)?;
        }
        if sharpness > 0.0 {
            aux = sum(aux, row)?;
            if (sharpness * 16.0).fract() == 0.0 {
                aux = sum(aux, allocation(sum(row, 6)?, 1)?)?;
            }
        }
        let clear_bytes = if (width, height) == output {
            0
        } else {
            output_bytes
        };
        Ok(Cost {
            work: sum(active_taps, clear_bytes / 3)?,

            viewport,
            input_bytes,
            output_bytes,
            auxiliary_bytes: aux,
            total_bytes: sum(sum(input_bytes, output_bytes)?, aux)?,
            active_taps,
            offsets,
            clear_bytes,
        })
    }
}

fn reserve<T>(n: usize) -> Result<Vec<T>, Limit> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Limit::Allocation)?;
    Ok(v)
}

fn zeros<T: Default + Clone>(n: usize) -> Result<Vec<T>, Limit> {
    let mut v = reserve(n)?;
    v.resize(n, T::default());
    Ok(v)
}

fn linear_table<T: TryFrom<usize>>(xs: &[Axis]) -> Result<Vec<LinearTap<T>>, Limit> {
    let mut result = reserve(xs.len())?;
    for x in xs {
        let index = |offset| T::try_from(offset).map_err(|_| Limit::Invalid(Error::Dimensions));
        result.push(LinearTap {
            left: index(x.indices[0])?,
            right: index(x.indices[1])?,
            fraction: (x.weights[1] * 256.0).round() as u16,
        });
    }
    Ok(result)
}

impl Plan {
    /// Compatibility entry point. Resource refusals map to WorkBudget.
    /// Use new_with_budget for exact reasons. Never silently change geometry.
    pub fn new(
        input: (usize, usize),
        output: (usize, usize),
        filter: Filter,
        layout: Layout,
        sharpness: f32,
    ) -> Result<Self, Error> {
        Self::new_with_budget(input, output, filter, layout, sharpness, Budget::default()).map_err(
            |e| match e {
                Limit::Invalid(e) => e,
                _ => Error::WorkBudget,
            },
        )
    }

    /// Check all sizes before any reservation. On failure the caller may keep
    /// the source or explicitly select another backend for the same request.
    pub fn new_with_budget(
        input: (usize, usize),
        output: (usize, usize),
        filter: Filter,
        layout: Layout,
        sharpness: f32,
        budget: Budget,
    ) -> Result<Self, Limit> {
        let c = Self::estimate(input, output, filter, layout, sharpness).map_err(Limit::Invalid)?;
        c.check(budget)?;
        let (w, h) = input;
        let (ow, oh) = output;
        let rect = c.viewport;
        let (width, height) = (rect.width, rect.height);
        let (mut sx, mut sy) = (w as f64, h as f64);
        if layout == Layout::Fill {
            let scale = (ow as f64 / sx).max(oh as f64 / sy);
            sx = ow as f64 / scale;
            sy = oh as f64 / scale;
        }
        // All products below were validated by estimate against slice limits.
        let xs = axis(w, width, sx, 3, filter)?;
        let ys = axis(h, height, sy, w * 3, filter)?;
        let (linear, wide) = match c.offsets {
            Offsets::Unused => (Vec::new(), Vec::new()),
            Offsets::Compact => (linear_table::<u16>(&xs)?, Vec::new()),
            Offsets::Wide => (Vec::new(), linear_table::<usize>(&xs)?),
        };
        let row = width * 3;
        let cached = if filter == Filter::Bilinear { row } else { 0 };
        Ok(Self {
            source_stride: w * 3,
            linear,
            wide,
            cache: [zeros(cached)?, zeros(cached)?],
            input_len: c.input_bytes,
            output_len: c.output_bytes,
            stride: ow * 3,
            rect,
            filter,
            xs,
            ys,
            sharpness,
            vertical: zeros(if filter == Filter::Lanczos3 && w <= width {
                w * 3
            } else {
                0
            })?,
            spare_taps: budget.work - c.work,
            padded: zeros(if sharpness > 0.0 && (sharpness * 16.0).fract() == 0.0 {
                row + 6
            } else {
                0
            })?,
            previous: zeros(if sharpness > 0.0 { row } else { 0 })?,
        })
    }

    pub fn viewport(&self) -> Rect {
        self.rect
    }

    /// Scalar Scale2x with direct BGRX output. No intermediate RGB image.
    /// As in edge_row, compare entire encoded RGB triples and clamp all borders.
    pub fn scale2x_bgrx(&self, src: &[u8], dst: &mut [u8]) -> Result<(), Error> {
        if self.filter != Filter::Scale2x {
            return Err(Error::RequiresDoubleSize);
        }
        if self.sharpness != 0.0 {
            return Err(Error::Sharpness);
        }
        if src.len() != self.input_len || (self.output_len / 3).checked_mul(4) != Some(dst.len()) {
            return Err(Error::Length);
        }
        let w = self.source_stride / 3;
        let pixel = |i: usize| [src[3 * i], src[3 * i + 1], src[3 * i + 2]];
        let bgrx = |[r, g, b]: [u8; 3]| [b, g, r, 0];
        for (y, rows) in dst.chunks_exact_mut(16 * w).enumerate() {
            let (top, bottom) = rows.split_at_mut(8 * w);
            let base = y * w;
            let above = base.saturating_sub(w);
            let below = (base + w).min(src.len() / 3 - w);
            let pairs = top.chunks_exact_mut(8).zip(bottom.chunks_exact_mut(8));
            for (x, (t, b)) in pairs.enumerate() {
                let c = pixel(base + x);
                let u = pixel(above + x);
                let d = pixel(below + x);
                let l = pixel(base + x.saturating_sub(1));
                let r = pixel(base + (x + 1).min(w - 1));
                let edge = u != d && l != r;
                let select = |side: [u8; 3], neighbor: [u8; 3]| bgrx(if edge && side == neighbor { side } else { c });
                t[..4].copy_from_slice(&select(u, l));
                t[4..].copy_from_slice(&select(u, r));
                b[..4].copy_from_slice(&select(d, l));
                b[4..].copy_from_slice(&select(d, r));
            }
        }
        Ok(())
    }

    /// Both buffers must be tightly packed row-major RGB8. No allocation.
    pub fn render(&mut self, src: &[u8], dst: &mut [u8]) -> Result<(), Error> {
        if src.len() != self.input_len || dst.len() != self.output_len {
            return Err(Error::Length);
        }
        let r = self.rect;
        if r.width * 3 != self.stride || r.height * self.stride != dst.len() {
            dst.fill(0);
        }
        let start = r.y * self.stride + r.x * 3;
        let mut tags = [usize::MAX; 2];
        let mut spare = self.spare_taps;
        for (j, y) in self.ys.iter().enumerate() {
            let pos = start + j * self.stride;
            let row = &mut dst[pos..pos + r.width * 3];
            match self.filter {
                Filter::Nearest => {
                    let source = &src[y.indices[0]..];
                    for (pixel, x) in row.chunks_exact_mut(3).zip(&self.xs) {
                        let k = x.indices[0];
                        pixel.copy_from_slice(&source[k..k + 3]);
                    }
                }
                Filter::Scale2x => edge_row(src, self.source_stride, j, row),
                Filter::Bilinear if !self.linear.is_empty() || !self.wide.is_empty() => {
                    let slots: [usize; 2] =
                        std::array::from_fn(|i| (y.indices[i] / self.source_stride) % 2);
                    for i in 0..2 {
                        let offset = y.indices[i];
                        let slot = slots[i];
                        if tags[slot] != offset {
                            let src_row = &src[offset..offset + self.source_stride];
                            if self.wide.is_empty() {
                                horizontal(src_row, &self.linear, &mut self.cache[slot]);
                            } else {
                                horizontal(src_row, &self.wide, &mut self.cache[slot]);
                            }
                            tags[slot] = offset;
                        }
                    }
                    let f = (y.weights[1] * 256.0).round() as u32;
                    combine(&self.cache[slots[0]], &self.cache[slots[1]], f, row);
                }
                Filter::Bilinear => {
                    filtered_row::<2>(src, &self.xs, y, &mut self.vertical, row, &mut spare)
                }
                Filter::Lanczos3 => {
                    filtered_row::<6>(src, &self.xs, y, &mut self.vertical, row, &mut spare)
                }
            }
        }
        if !self.padded.is_empty() {
            // Multiples of 1/16 have an exact integer path. A padded copy
            // keeps original left/right neighbors independent of writes.
            let n = r.width * 3;
            let gain = (self.sharpness * 16.0) as i16;
            for j in 0..r.height {
                let pos = start + j * self.stride;
                let (row, rest) = dst[pos..].split_at_mut(n);
                let buf = &mut self.padded;
                buf[3..n + 3].copy_from_slice(row);
                buf[..3].copy_from_slice(&row[..3]);
                buf[n + 3..].copy_from_slice(&row[n - 3..]);
                let center = &buf[3..n + 3];
                let up = if j == 0 { center } else { &self.previous[..] };
                let down = if j + 1 == r.height {
                    center
                } else {
                    &rest[self.stride - n..self.stride]
                };
                fixed_sharp(row, buf, up, down, gain);
                self.previous.copy_from_slice(center);
            }
        } else if self.sharpness > 0.0 {
            // Save original neighbors before overwriting each channel.
            for j in 0..r.height {
                let mut left = [0; 3];
                for (i, above) in self.previous.iter_mut().enumerate() {
                    let k = start + j * self.stride + i;
                    let v = dst[k];
                    let l = if i < 3 { v } else { left[i % 3] };
                    let right = if i + 3 < r.width * 3 { dst[k + 3] } else { v };
                    let up = if j == 0 { v } else { *above };
                    let down = if j + 1 < r.height {
                        dst[k + self.stride]
                    } else {
                        v
                    };
                    let mean = (l as f32 + right as f32 + up as f32 + down as f32) * 0.25;
                    dst[k] = (v as f32 + self.sharpness * (v as f32 - mean)).round() as u8;
                    left[i % 3] = v;
                    *above = v;
                }
            }
        }
        Ok(())
    }
}

fn fixed_sharp(out: &mut [u8], buf: &[u8], up: &[u8], down: &[u8], gain: i16) {
    let n = out.len();
    assert!(buf.len() >= n + 6 && up.len() >= n && down.len() >= n);
    for i in 0..n {
        let v = buf[i + 3] as i16;
        let sum = buf[i] as i16 + buf[i + 6] as i16 + up[i] as i16 + down[i] as i16;
        // Numerator range -16320..=32672, including half-up rounding.
        out[i] = ((64 * v + gain * (4 * v - sum) + 32) >> 6).clamp(0, 255) as u8;
    }
}

fn horizontal<T: Copy + Into<usize>>(src: &[u8], taps: &[LinearTap<T>], out: &mut [u16]) {
    for (rgb, t) in out.chunks_exact_mut(3).zip(taps) {
        let a: usize = t.left.into();
        let b: usize = t.right.into();
        let l = &src[a..a + 3];
        let r = &src[b..b + 3];
        for c in 0..3 {
            rgb[c] = l[c] as u16 * (256 - t.fraction) + r[c] as u16 * t.fraction;
        }
    }
}

fn combine(a: &[u16], b: &[u16], f: u32, out: &mut [u8]) {
    for ((v, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *v = ((x as u32 * (256 - f) + y as u32 * f + 32768) >> 16) as u8;
    }
}

// Each corner inherits an agreeing pair of orthogonal neighbors only
// when both opposite pairs disagree. Clamp neighbors to the image.
fn edge_row(src: &[u8], stride: usize, j: usize, out: &mut [u8]) {
    let pos = j / 2 * stride;
    let above = pos.saturating_sub(stride);
    let below = (pos + stride).min(src.len() - stride);
    let pixel = |k: usize| &src[k..k + 3];
    for (i, pair) in out.chunks_exact_mut(6).enumerate() {
        let x = i * 3;
        let center = pixel(pos + x);
        let up = pixel(above + x);
        let down = pixel(below + x);
        let left = pixel(pos + x.saturating_sub(3));
        let right = pixel(pos + (x + 3).min(stride - 3));
        let side = if j % 2 == 0 { up } else { down };
        let edge = up != down && left != right;
        pair[..3].copy_from_slice(if edge && side == left { side } else { center });
        pair[3..].copy_from_slice(if edge && side == right { side } else { center });
    }
}

fn filtered_row<const N: usize>(
    src: &[u8],
    xs: &[Axis],
    y: &Axis,
    tmp: &mut [f32],
    row: &mut [u8],
    spare: &mut usize,
) {
    // During reductions a full source row can exceed the original tap budget.
    // Reserve the vertical pass plus worst-case direct recomputation of
    // every output pixel. If short, stay within the original row allowance.
    let vertical = tmp.len() / 3 * N;
    if tmp.is_empty() || *spare < vertical {
        for (pixel, x) in row.chunks_exact_mut(3).zip(xs) {
            pixel.copy_from_slice(&sample::<N>(src, x, y));
        }
        return;
    }
    *spare -= vertical;
    let mut resolved = 0;
    // Contiguous, independent channels let LLVM vectorize without target intrinsics.
    let len = tmp.len();
    for j in 0..N {
        let start = y.indices[j];
        let source = &src[start..start + len];
        let weight = y.weights[j];
        if j == 0 {
            for (v, &s) in tmp.iter_mut().zip(source) {
                *v = s as f32 * weight;
            }
        } else {
            for (v, &s) in tmp.iter_mut().zip(source) {
                *v += s as f32 * weight;
            }
        }
    }
    for (pixel, x) in row.chunks_exact_mut(3).zip(xs) {
        let mut sum = [0.0f32; 3];
        for i in 0..N {
            let k = x.indices[i];
            let rgb = &tmp[k..k + 3];
            for c in 0..3 {
                sum[c] += rgb[c] * x.weights[i];
            }
        }
        // Reassociation may change rounding near half-integers. Resolve ties
        // using the original 2D order, before sharpening can amplify a difference.
        if sum
            .iter()
            .any(|&v| (v - (v as i32 as f32 + 0.5)).abs() < if N == 2 { 0.0002 } else { 0.004 })
        {
            pixel.copy_from_slice(&sample::<N>(src, x, y));
            resolved += 1;
            continue;
        }
        for c in 0..3 {
            let mut value = (sum[c] + 0.5) as u8;
            if N == 6 {
                let left = x.indices[2] + c;
                let right = x.indices[3] + c;
                let a = src[y.indices[2] + left];
                let b = src[y.indices[2] + right];
                let d = src[y.indices[3] + left];
                let e = src[y.indices[3] + right];
                value = value.clamp(a.min(b).min(d.min(e)), a.max(b).max(d.max(e)));
            }
            pixel[c] = value;
        }
    }
    // A non-tie saves N² source reads minus the four anti-ringing taps.
    *spare += (xs.len() - resolved) * (N * N - if N == 6 { 4 } else { 0 });
}

// Direct 2D reference for reductions and rounding ties.
fn sample<const N: usize>(src: &[u8], x: &Axis, y: &Axis) -> [u8; 3] {
    let mut sum = [0.0; 3];
    let mut lo = [255u8; 3];
    let mut hi = [0u8; 3];
    for j in 0..N {
        for i in 0..N {
            let k = y.indices[j] + x.indices[i];
            let weight = y.weights[j] * x.weights[i];
            for c in 0..3 {
                let v = src[k + c];
                sum[c] += weight * v as f32;
                if N == 6 && (2..4).contains(&i) && (2..4).contains(&j) {
                    lo[c] = lo[c].min(v);
                    hi[c] = hi[c].max(v);
                }
            }
        }
    }
    std::array::from_fn(|c| {
        if N == 6 {
            (sum[c].round() as u8).clamp(lo[c], hi[c])
        } else {
            sum[c].round() as u8
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Filter::*;
    use Layout::*;

    #[test]
    fn direct_scale2x_exhaustive_neighborhoods() {
        let mut plan = Plan::new((3, 3), (6, 6), Scale2x, Stretch, 0.).unwrap();
        let mut rgb = [0; 108];
        let mut direct = [0xff; 144];
        let mut src = [0; 27];
        for mask in 0..512 {
            for (i, p) in src.chunks_exact_mut(3).enumerate() {
                p.copy_from_slice(if mask & (1 << i) == 0 { &[1, 2, 3] } else { &[254, 9, 0] });
            }
            plan.render(&src, &mut rgb).unwrap();
            plan.scale2x_bgrx(&src, &mut direct).unwrap();
            for (v, p) in rgb.chunks_exact(3).zip(direct.chunks_exact(4)) {
                assert_eq!(p, [v[2], v[1], v[0], 0], "mask {mask}");
            }
        }
        assert_eq!(plan.scale2x_bgrx(&src, &mut direct[1..]), Err(Error::Length));
        assert_eq!(plan.scale2x_bgrx(&src[1..], &mut direct), Err(Error::Length));
        let sharp = Plan::new((3, 3), (6, 6), Scale2x, Stretch, 0.5).unwrap();
        assert_eq!(sharp.scale2x_bgrx(&src, &mut direct), Err(Error::Sharpness));
    }

    #[test]
    fn integer_pixels_and_bars() {
        let mut p = Plan::new((2, 1), (5, 4), Nearest, Integer, 0.0).unwrap();
        let mut dst = [99; 60];
        p.render(&[1, 2, 3, 4, 5, 6], &mut dst).unwrap();
        assert_eq!(&dst[..15], &[0; 15]);
        for row in dst[15..45].chunks_exact(15) {
            assert_eq!(row, &[1, 2, 3, 1, 2, 3, 4, 5, 6, 4, 5, 6, 0, 0, 0]);
        }
        assert_eq!(&dst[45..], &[0; 15]);
    }

    #[test]
    fn geometry() {
        let fit = |input| {
            Plan::new(input, (2560, 1440), Lanczos3, Fit, 1.0)
                .unwrap()
                .viewport()
        };
        assert_eq!(
            fit((1920, 1080)),
            Rect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440
            }
        );
        assert_eq!(
            fit((640, 480)),
            Rect {
                x: 320,
                y: 0,
                width: 1920,
                height: 1440
            }
        );
        let mut p = Plan::new((4, 1), (2, 1), Nearest, Fill, 0.0).unwrap();
        let mut dst = [0; 6];
        p.render(&[0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3], &mut dst)
            .unwrap();
        assert_eq!(dst, [1, 1, 1, 2, 2, 2]);
    }

    #[test]
    fn ramp_and_clamped_edges() {
        for filter in [Bilinear, Lanczos3] {
            let mut p = Plan::new((2, 1), (5, 1), filter, Stretch, 0.0).unwrap();
            let mut dst = [0; 15];
            p.render(&[20, 20, 20, 220, 220, 220], &mut dst).unwrap();
            assert_eq!((dst[0], dst[6], dst[12]), (20, 120, 220));
            assert!(dst.windows(2).all(|w| w[0] <= w[1]));
            if filter == Bilinear {
                assert_eq!((dst[3], dst[9]), (40, 200));
            }
        }
    }

    #[test]
    fn sharpen_and_reuse() {
        let mut p = Plan::new((1, 3), (1, 3), Nearest, Fit, 1.0).unwrap();
        let mut dst = [0; 9];
        p.render(&[0, 0, 0, 100, 100, 100, 0, 0, 0], &mut dst)
            .unwrap();
        assert_eq!(dst, [0, 0, 0, 150, 150, 150, 0, 0, 0]);
        p.render(&[57; 9], &mut dst).unwrap();
        assert_eq!(dst, [57; 9]);
    }

    #[test]
    fn rejects_invalid() {
        assert!(matches!(
            Plan::new((usize::MAX, 1), (1, 1), Nearest, Fit, 0.0),
            Err(Error::Dimensions)
        ));
        assert!(matches!(
            Plan::new((2, 1), (1, 1), Nearest, Integer, 0.0),
            Err(Error::IntegerTooSmall)
        ));
        assert!(matches!(
            Plan::new((1, 1), (1, 1), Nearest, Fit, f32::NAN),
            Err(Error::Sharpness)
        ));
        assert!(matches!(
            Plan::new((1, 1), (4096, 4096), Lanczos3, Fit, 0.0),
            Err(Error::WorkBudget)
        ));
        let mut p = Plan::new((1, 1), (1, 1), Nearest, Fit, 0.0).unwrap();
        assert_eq!(p.render(&[], &mut [0; 3]), Err(Error::Length));
        assert_eq!(p.render(&[0; 3], &mut []), Err(Error::Length));
    }

    #[test]
    fn matches_direct_filter() {
        for (input, output, layout) in [
            ((5, 3), (8, 7), Fit),
            ((9, 7), (12, 10), Fill),
            ((8, 6), (12, 9), Stretch),
            ((1, 1), (3, 7), Stretch),
            ((13, 7), (5, 4), Fit),
            ((7, 5), (21, 16), Integer),
            ((48, 27), (64, 36), Fit),
        ] {
            for f in [Bilinear, Lanczos3] {
                for sharp in [0.0, 0.5, 0.65, 1.0] {
                    let mut fast = Plan::new(input, output, f, layout, sharp).unwrap();
                    let mut direct = Plan::new(input, output, f, layout, sharp).unwrap();
                    direct.vertical.clear();
                    direct.linear.clear();
                    direct.wide.clear();
                    direct.padded.clear();
                    let mut a = vec![0; fast.output_len];
                    let mut b = a.clone();
                    for seed in [17, 93] {
                        let src: Vec<u8> = (0..fast.input_len)
                            .map(|i| (i * seed + i / 7) as u8)
                            .collect();
                        fast.render(&src, &mut a).unwrap();
                        direct.render(&src, &mut b).unwrap();
                        assert!(
                            close(&a, &b, f, sharp),
                            "{input:?} {output:?} {f:?} {sharp}"
                        );
                    }
                }
            }
        }
    }

    fn close(a: &[u8], b: &[u8], f: Filter, sharp: f32) -> bool {
        let limit = if f != Bilinear {
            0
        } else if sharp == 0.0 {
            1
        } else {
            3
        };
        a.iter().zip(b).all(|(&x, &y)| x.abs_diff(y) <= limit)
    }

    #[test]
    fn diagonal_and_edges() {
        let mut p = Plan::new((3, 3), (6, 6), Scale2x, Fit, 0.0).unwrap();
        let src: Vec<u8> = [1, 0, 0, 0, 1, 0, 0, 0, 1]
            .into_iter()
            .flat_map(|x| [x; 3])
            .collect();
        let mut dst = [0; 108];
        p.render(&src, &mut dst).unwrap();
        for (row, expected) in dst
            .chunks_exact(18)
            .zip(["110000", "101000", "011100", "001110", "000101", "000011"])
        {
            for (rgb, v) in row.chunks_exact(3).zip(expected.bytes()) {
                assert_eq!(rgb, &[v - b'0'; 3]);
            }
        }
        assert_eq!(p.render(&[0; 36], &mut dst), Err(Error::Length));
        assert!(matches!(
            Plan::new((3, 3), (6, 7), Scale2x, Fit, 0.0),
            Err(Error::RequiresDoubleSize)
        ));
        let mut single = Plan::new((1, 1), (2, 2), Scale2x, Integer, 0.0).unwrap();
        let mut out = [0; 12];
        single.render(&[2, 3, 4], &mut out).unwrap();
        assert_eq!(out, [2, 3, 4].repeat(4).as_slice());
    }

    // cargo test --release --offline -j1 -p frost-render synthetic_scaling -- --ignored --nocapture
    #[test]
    #[ignore = "manual CPU microbenchmark"]
    fn synthetic_scaling() {
        use std::{hint::black_box, time::Instant};
        for ((w, h), (ow, oh)) in [
            ((1280, 720), (1920, 1080)),
            ((1920, 1080), (2560, 1440)),
            ((1280, 720), (2560, 1440)),
        ] {
            let src: Vec<u8> = (0..w * h * 3).map(|i| (i * 37 + i / 17) as u8).collect();
            let mut dst = vec![0; ow * oh * 3];
            for sharp in [0.0, 0.5] {
                for f in [Nearest, Bilinear, Lanczos3, Scale2x] {
                    if (ow == 2 * w) != (f == Scale2x) {
                        continue;
                    }
                    let mut p = Plan::new((w, h), (ow, oh), f, Fit, sharp).unwrap();
                    let bytes = (p.xs.capacity() + p.ys.capacity()) * std::mem::size_of::<Axis>()
                        + p.vertical.capacity() * 4
                        + p.previous.capacity()
                        + p.padded.capacity()
                        + p.wide.capacity() * size_of::<LinearTap<usize>>()
                        + p.linear.capacity() * std::mem::size_of::<LinearTap>()
                        + p.cache.iter().map(|r| r.capacity() * 2).sum::<usize>();
                    p.render(&src, &mut dst).unwrap();
                    if matches!(f, Bilinear | Lanczos3) {
                        let mut reference = vec![0; dst.len()];
                        let mut direct = Plan::new((w, h), (ow, oh), f, Fit, sharp).unwrap();
                        direct.vertical.clear();
                        direct.linear.clear();
                        direct.wide.clear();
                        direct.padded.clear();
                        direct.render(&src, &mut reference).unwrap();
                        println!(
                            "{f:?} max channel error {}",
                            reference
                                .iter()
                                .zip(&dst)
                                .map(|(x, y)| x.abs_diff(*y))
                                .max()
                                .unwrap()
                        );
                        assert!(
                            close(&reference, &dst, f, sharp),
                            "{f:?} {w}x{h} differs from direct filter"
                        );
                    }
                    let mut times = [0u128; 3];
                    for t in &mut times {
                        let start = Instant::now();
                        p.render(black_box(&src), black_box(&mut dst)).unwrap();
                        black_box(&dst);
                        *t = start.elapsed().as_nanos();
                    }
                    times.sort_unstable();
                    println!(
                    "{f:?} {w}x{h} -> {ow}x{oh} sharp {sharp} plan heap {bytes} B median {:.3} ms",
                    times[1] as f64 / 1e6
                );
                }
            }
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use Filter::*;
    use Layout::*;

    #[test]
    fn estimate_only_4k_to_8k() {
        let c = Plan::estimate((3840, 2160), (7680, 4320), Bilinear, Fit, 0.0).unwrap();
        assert_eq!((c.input_bytes, c.output_bytes), (24_883_200, 99_532_800));
        assert_eq!(c.work, 132_710_400);
        assert_eq!(c.offsets, Offsets::Compact);
        assert_eq!(
            c.auxiliary_bytes,
            12000 * size_of::<Axis>() + 7680 * (size_of::<LinearTap>() + 12)
        );
        let exact = Budget {
            bytes: c.total_bytes,
            work: c.work,
        };
        assert_eq!(c.check(exact), Ok(()));
        assert_eq!(
            c.check(Budget {
                bytes: exact.bytes - 1,
                ..exact
            }),
            Err(Limit::Memory)
        );
        assert_eq!(
            c.check(Budget {
                work: exact.work - 1,
                ..exact
            }),
            Err(Limit::Work)
        );
        let sharp = Plan::estimate((3840, 2160), (7680, 4320), Bilinear, Fit, 0.5).unwrap();
        assert_eq!(sharp.check(Budget::default()), Err(Limit::Work));
        let bars = Plan::estimate((640, 480), (7680, 4320), Nearest, Fit, 0.0).unwrap();
        assert_eq!(
            bars.viewport,
            Rect {
                x: 960,
                y: 0,
                width: 5760,
                height: 4320
            }
        );
        assert_eq!(bars.work, 5760 * 4320 + 7680 * 4320);
    }

    #[test]
    fn offsets_and_extreme_sizes() {
        for (w, kind) in [(21846, Offsets::Compact), (21847, Offsets::Wide)] {
            let c = Plan::estimate((w, 1), (1, 1), Bilinear, Stretch, 0.0).unwrap();
            assert_eq!(c.offsets, kind);
        }
        let tap = Axis {
            indices: [65535, 65538, 0, 0, 0, 0],
            weights: [0.5, 0.5, 0.0, 0.0, 0.0, 0.0],
        };
        assert!(linear_table::<u16>(std::slice::from_ref(&tap)).is_err());
        assert_eq!(linear_table::<usize>(&[tap]).unwrap()[0].right, 65538);
        for out in [
            (0, 1),
            (usize::MAX, 2),
            (1, usize::MAX),
            (isize::MAX as usize / 3, 1),
        ] {
            assert_eq!(
                Plan::estimate((1, 1), out, Nearest, Stretch, 0.0),
                Err(Error::Dimensions)
            );
        }
    }

    #[test]
    fn tiny_exact_budget_and_refusal() {
        let c = Plan::estimate((1, 1), (2, 2), Bilinear, Fit, 0.5).unwrap();
        let make = |work| {
            Plan::new_with_budget(
                (1, 1),
                (2, 2),
                Bilinear,
                Fit,
                0.5,
                Budget {
                    bytes: c.total_bytes,
                    work,
                },
            )
        };
        assert!(matches!(make(c.work - 1), Err(Limit::Work)));
        let mut dst = [0; 12];
        make(c.work).unwrap().render(&[1, 2, 3], &mut dst).unwrap();
        assert_eq!(dst, [1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2, 3]);
    }
}
