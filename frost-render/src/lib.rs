//! CPU reference for a future Vulkan shader. Only two packed RGB8 frames
//! are used. Exhaustive search is intended for correctness, not real time.

pub mod scaling;
const BLOCK: i32 = 8;
pub const MAX_SIDE: usize = 4096;
/// Maximum full inter-frame motion per axis, in pixels.
pub const MAX_RADIUS: i32 = 8;
/// Conservative CPU search limit, counting even out-of-bounds candidates.
pub const MAX_CANDIDATE_PAIRS: usize = 8_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Dimensions,
    Length,
    Radius,
    WorkBudget,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Generated(Vec<u8>),
    /// Repeat a source without incrementing the generated-frame count.
    Skip,
}

struct Frame<'a> {
    rgb: &'a [u8],
    width: i32,
    height: i32,
}

impl Frame<'_> {
    fn index(&self, x: i32, y: i32) -> usize {
        ((y * self.width + x) * 3) as usize
    }

    // Half-pixel coordinates. An integral coordinate needs no next texel.
    fn sample(&self, x: i32, y: i32) -> Option<[u32; 3]> {
        if x < 0 || y < 0 || x > 2 * (self.width - 1) || y > 2 * (self.height - 1) {
            return None;
        }
        let left = x / 2;
        let right = (x + 1) / 2;
        let top = y / 2;
        let bottom = (y + 1) / 2;
        let taps = [
            self.index(left, top),
            self.index(right, top),
            self.index(left, bottom),
            self.index(right, bottom),
        ];
        Some(std::array::from_fn(|c| {
            (taps.iter().map(|&i| self.rgb[i + c] as u32).sum::<u32>() + 2) / 4
        }))
    }
}

fn luma([r, g, b]: [u32; 3]) -> u32 {
    (77 * r + 150 * g + 29 * b + 128) / 256
}

#[derive(Clone, Copy)]
struct Block {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Block {
    fn pixels(self) -> impl Iterator<Item = (i32, i32)> {
        (self.y..self.y + self.h).flat_map(move |y| (self.x..self.x + self.w).map(move |x| (x, y)))
    }

    fn motion(self, a: &Frame, b: &Frame, radius: i32) -> (i32, i32) {
        let mut best = (0, 0);
        let mut best_sum = u32::MAX / 64;
        let mut best_count = 1;
        let mut best_distance = i32::MAX;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                let mut sum = 0;
                let mut count = 0;
                for (x, y) in self.pixels() {
                    if let (Some(p), Some(q)) = (
                        a.sample(2 * x - dx, 2 * y - dy),
                        b.sample(2 * x + dx, 2 * y + dy),
                    ) {
                        sum += luma(p).abs_diff(luma(q));
                        count += 1;
                    }
                }
                // Compare mean SAD exactly, requiring at least half the block.
                if count * 2 < (self.w * self.h) as u32 {
                    continue;
                }
                let distance = dx * dx + dy * dy;
                if (sum * best_count, distance) < (best_sum * count, best_distance) {
                    best = (dx, dy);
                    best_sum = sum;
                    best_count = count;
                    best_distance = distance;
                }
            }
        }
        best
    }
}

/// Estimate t=0.5. Inputs are row-major RGB8 without padding. Each side
/// must be 1..=MAX_SIDE. Radius 0 disables motion search.
/// Returns Error::WorkBudget before checking buffer lengths if
/// width × height × (2 × radius + 1)² exceeds MAX_CANDIDATE_PAIRS.
/// Skip likely cuts or low-confidence pairs using aligned RGB differences.
/// This heuristic can miss similar scenes and reject large real motion.
pub fn midpoint(
    first: &[u8],
    second: &[u8],
    width: usize,
    height: usize,
    radius: i32,
) -> Result<Outcome, Error> {
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err(Error::Dimensions);
    }
    if !(0..=MAX_RADIUS).contains(&radius) {
        return Err(Error::Radius);
    }
    let span = (radius as usize)
        .checked_mul(2)
        .and_then(|n| n.checked_add(1))
        .ok_or(Error::WorkBudget)?;
    let work = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(span))
        .and_then(|n| n.checked_mul(span))
        .ok_or(Error::WorkBudget)?;
    if work > MAX_CANDIDATE_PAIRS {
        return Err(Error::WorkBudget);
    }
    let len = width * height * 3;
    if first.len() != len || second.len() != len {
        return Err(Error::Length);
    }
    let a = Frame {
        rgb: first,
        width: width as i32,
        height: height as i32,
    };
    let b = Frame { rgb: second, ..a };
    let mut out = vec![0; len];
    let mut reliable = 0;
    for y in (0..a.height).step_by(BLOCK as usize) {
        for x in (0..a.width).step_by(BLOCK as usize) {
            let block = Block {
                x,
                y,
                w: BLOCK.min(a.width - x),
                h: BLOCK.min(a.height - y),
            };
            let (dx, dy) = block.motion(&a, &b, radius);
            for (i, j) in block.pixels() {
                let p = a.sample(2 * i - dx, 2 * j - dy);
                let q = b.sample(2 * i + dx, 2 * j + dy);
                let color = match (p, q) {
                    (Some(p), Some(q)) => {
                        // Check chroma as well, even for equal-luma cuts.
                        if (0..3).all(|c| p[c].abs_diff(q[c]) <= 40) {
                            reliable += 1;
                        }
                        std::array::from_fn(|c| (p[c] + q[c] + 1) / 2)
                    }
                    (Some(p), None) | (None, Some(p)) => p,
                    // Opposite edges can invalidate both taps at a corner.
                    (None, None) => std::array::from_fn(|c| first[a.index(i, j) + c] as u32),
                };
                let k = a.index(i, j);
                out[k..k + 3].copy_from_slice(&color.map(|v| v as u8));
            }
        }
    }
    if reliable * 3 < width * height * 2 {
        return Ok(Outcome::Skip);
    }
    Ok(Outcome::Generated(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(offset: usize) -> Vec<u8> {
        (0..32 * 16)
            .flat_map(|i| {
                let x = (i % 32 + 32 - offset) % 32;
                [((x * x * 7 + x * 23 + i / 32 * 31) % 251) as u8; 3]
            })
            .collect()
    }

    #[test]
    fn static_frame() {
        let a = pattern(0);
        assert_eq!(midpoint(&a, &a, 32, 16, 3), Ok(Outcome::Generated(a)));
    }

    #[test]
    fn translated_two_pixels() {
        let (a, b, target) = (pattern(0), pattern(2), pattern(1));
        let Ok(Outcome::Generated(out)) = midpoint(&a, &b, 32, 16, 3) else {
            panic!()
        };
        let error = |img: &[u8]| {
            img.iter()
                .zip(&target)
                .map(|(&v, &t)| v.abs_diff(t) as usize)
                .sum::<usize>()
        };
        let fade: Vec<_> = a
            .iter()
            .zip(&b)
            .map(|(&p, &q)| ((p as u16 + q as u16 + 1) / 2) as u8)
            .collect();
        assert_eq!(error(&out), 0);
        assert!(error(&out) < error(&fade));
    }

    #[test]
    fn borders_and_occlusion() {
        let a = [10; 9 * 11 * 3];
        let mut b = a;
        b[..9 * 3].fill(240);
        let Ok(Outcome::Generated(out)) = midpoint(&a, &b, 9, 11, MAX_RADIUS) else {
            panic!()
        };
        assert_eq!(out.len(), a.len());
        let f = Frame {
            rgb: &[0, 0, 0, 40, 40, 40, 80, 80, 80, 120, 120, 120],
            width: 2,
            height: 2,
        };
        assert_eq!(f.sample(1, 1), Some([60; 3]));
        assert_eq!(f.sample(3, 1), None);
    }

    #[test]
    fn diagonal_corners() {
        let a = pattern(0);
        let mut b = pattern(2);
        b.rotate_right(2 * 32 * 3);
        let Ok(Outcome::Generated(out)) = midpoint(&a, &b, 32, 16, 2) else {
            panic!()
        };
        assert_eq!(out[31 * 3], a[31 * 3]);
        assert_eq!(out[33 * 3], a[0]);
    }

    #[test]
    fn scene_cut() {
        assert_eq!(midpoint(&[0; 192], &[255; 192], 8, 8, 2), Ok(Outcome::Skip));
    }

    #[test]
    fn rejects_excess_work_before_buffer_checks() {
        assert_eq!(midpoint(&[], &[], 1920, 1080, 1), Err(Error::WorkBudget));
    }

    #[test]
    fn invalid_input() {
        for (w, h) in [(0, 1), (1, 0), (usize::MAX, 1), (1, MAX_SIDE + 1)] {
            assert_eq!(midpoint(&[], &[], w, h, 1), Err(Error::Dimensions));
        }
        assert_eq!(midpoint(&[0; 2], &[0; 3], 1, 1, 1), Err(Error::Length));
        assert_eq!(midpoint(&[0; 3], &[0; 4], 1, 1, 1), Err(Error::Length));
        for r in [-1, MAX_RADIUS + 1] {
            assert_eq!(midpoint(&[0; 3], &[0; 3], 1, 1, r), Err(Error::Radius));
        }
    }
}
