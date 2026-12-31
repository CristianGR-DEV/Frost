//! Test-only scalar reference of the licensed AMD FSR1 FP32 sample.
//! Independently addresses the twelve EASU taps as integer coordinates,
//! rather than using the production shader's normalized gather callbacks.
//! Algorithms and approximate reciprocal constants derive from
//! GPUOpen-Effects/FidelityFX-FSR at a21ffb8f6c13233ba336352bdff293894c706575
//! (MIT; Advanced Micro Devices, Inc. 2021 and Michal Drobot 2014).
//! Complete original headers and notices: third_party/fsr1/.

type Color = [f32; 3];
const TAPS: [(i32, i32); 12] = [
    (0, -1),
    (1, -1),
    (-1, 1),
    (0, 1),
    (0, 0),
    (-1, 0),
    (1, 1),
    (2, 1),
    (2, 0),
    (1, 0),
    (1, 2),
    (0, 2),
];
const CENTERS: [usize; 4] = [4, 9, 3, 6];
const GRADIENTS: [[usize; 5]; 4] = [
    [0, 5, 4, 9, 3],
    [1, 4, 9, 8, 6],
    [4, 2, 3, 6, 11],
    [9, 3, 6, 7, 10],
];
fn luma(c: Color) -> f32 {
    c[2] * 0.5 + (c[0] * 0.5 + c[1])
}
fn lo_rcp(v: f32) -> f32 {
    f32::from_bits(0x7ef07ebb_u32.wrapping_sub(v.to_bits()))
}
fn lo_rsq(v: f32) -> f32 {
    f32::from_bits(0x5f347d74_u32.wrapping_sub(v.to_bits() >> 1))
}
fn med_rcp(v: f32) -> f32 {
    let b = f32::from_bits(0x7ef19fff_u32.wrapping_sub(v.to_bits()));
    b * (-b * v + 2.)
}
fn idx(w: usize, h: usize, x: i32, y: i32) -> usize {
    y.clamp(0, h as i32 - 1) as usize * w + x.clamp(0, w as i32 - 1) as usize
}
fn read_rgb(src: &[u8], w: usize, h: usize, x: i32, y: i32) -> Color {
    let i = idx(w, h, x, y) * 3;
    std::array::from_fn(|c| src[i + c] as f32 * (1. / 255.))
}
fn easu(src: &[u8], w: usize, h: usize, ow: usize, oh: usize, x: usize, y: usize) -> Color {
    let sx = (w as f32) * (1. / ow as f32);
    let sy = (h as f32) * (1. / oh as f32);
    let px = x as f32 * sx + (0.5 * w as f32 * (1. / ow as f32) - 0.5);
    let py = y as f32 * sy + (0.5 * h as f32 * (1. / oh as f32) - 0.5);
    let fx = px.floor();
    let fy = py.floor();
    let tx = px - fx;
    let ty = py - fy;
    let data = TAPS.map(|(dx, dy)| read_rgb(src, w, h, fx as i32 + dx, fy as i32 + dy));
    let lum = data.map(luma);
    let weights = [
        (1. - tx) * (1. - ty),
        tx * (1. - ty),
        (1. - tx) * ty,
        tx * ty,
    ];
    let mut dx = 0.;
    let mut dy = 0.;
    let mut len = 0.;
    for (&weight, indices) in weights.iter().zip(GRADIENTS) {
        let [a, b, c, d, e] = indices.map(|i| lum[i]);
        let dir_x = d - b;
        let dir_y = e - a;
        dx += dir_x * weight;
        dy += dir_y * weight;
        let edge_x = (dir_x.abs() * lo_rcp((d - c).abs().max((c - b).abs()))).clamp(0., 1.);
        let edge_y = (dir_y.abs() * lo_rcp((e - c).abs().max((c - a).abs()))).clamp(0., 1.);
        len += edge_x * edge_x * weight;
        len += edge_y * edge_y * weight;
    }
    let mag = dx * dx + dy * dy;
    if mag < 1. / 32768. {
        dx = 1.;
    } else {
        let inv = lo_rsq(mag);
        dx *= inv;
        dy *= inv;
    }
    len *= 0.5;
    len *= len;
    let stretch = (dx * dx + dy * dy) * lo_rcp(dx.abs().max(dy.abs()));
    let lx = 1. + (stretch - 1.) * len;
    let ly = 1. - 0.5 * len;
    let lob = 0.5 + (0.25 - 0.04 - 0.5) * len;
    let clip = lo_rcp(lob);
    let mut sum = [0.; 3];
    let mut sumw = 0.;
    for ((ix, iy), rgb) in TAPS.into_iter().zip(data) {
        let offx = ix as f32 - tx;
        let offy = iy as f32 - ty;
        let vx = (offx * dx + offy * dy) * lx;
        let vy = (offx * (-dy) + offy * dx) * ly;
        let d2 = (vx * vx + vy * vy).min(clip);
        let b = 0.4 * d2 - 1.;
        let a = lob * d2 - 1.;
        let weight = (25. / 16. * (b * b) - (25. / 16. - 1.)) * (a * a);
        for c in 0..3 {
            sum[c] += rgb[c] * weight;
        }
        sumw += weight;
    }
    std::array::from_fn(|c| {
        let lo = CENTERS
            .iter()
            .map(|&i| data[i][c])
            .fold(f32::INFINITY, f32::min);
        let hi = CENTERS
            .iter()
            .map(|&i| data[i][c])
            .fold(f32::NEG_INFINITY, f32::max);
        (sum[c] * (1. / sumw)).clamp(lo, hi)
    })
}
fn rcas(data: &[Color], w: usize, h: usize, x: i32, y: i32, stops: u8) -> Color {
    let around = [(0, -1), (-1, 0), (1, 0), (0, 1)].map(|(dx, dy)| data[idx(w, h, x + dx, y + dy)]);
    let center = data[idx(w, h, x, y)];
    let mut lobe = f32::NEG_INFINITY;
    for c in 0..3 {
        let mn = around.iter().map(|p| p[c]).fold(f32::INFINITY, f32::min);
        let mx = around
            .iter()
            .map(|p| p[c])
            .fold(f32::NEG_INFINITY, f32::max);
        let hit_min = mn.min(center[c]) * (1. / (4. * mx));
        let hit_max = (1. - mx.max(center[c])) * (1. / (4. * mn - 4.));
        lobe = lobe.max((-hit_min).max(hit_max));
    }
    let lobe = lobe.clamp(-(0.25 - 1. / 16.), 0.) * 2f32.powi(-i32::from(stops));
    let rcp = med_rcp(4. * lobe + 1.);
    std::array::from_fn(|c| {
        let value = (lobe * around[0][c]
            + lobe * around[1][c]
            + lobe * around[3][c]
            + lobe * around[2][c]
            + center[c])
            * rcp;
        if value.is_finite() {
            value
        } else {
            center[c]
        }
    })
}

/// Direct active-rectangle reference, followed by RCAS. Not production CPU
/// upscaling; deliberately small fixtures only.
pub(crate) fn render(
    src: &[u8],
    input: (usize, usize),
    output: (usize, usize),
    stops: u8,
) -> Vec<u8> {
    let (w, h) = input;
    let (ow, oh) = output;
    let plan =
        super::fsr1_plan::Resources::plan((w as u32, h as u32), (ow as u32, oh as u32), stops)
            .unwrap();
    let [x0, y0, rw, rh] = plan.viewport.map(|x| x as usize);
    let mut intermediate = Vec::with_capacity(rw * rh);
    for y in 0..rh {
        for x in 0..rw {
            intermediate.push(easu(src, w, h, rw, rh, x, y));
        }
    }
    let mut result = vec![0; ow * oh * 3];
    for y in 0..rh {
        for x in 0..rw {
            let color = rcas(&intermediate, rw, rh, x as i32, y as i32, stops);
            for c in 0..3 {
                result[((y + y0) * ow + x + x0) * 3 + c] =
                    (color[c].clamp(0., 1.) * 255. + 0.5) as u8;
            }
        }
    }
    result
}

#[test]
fn reference_clamps_and_preserves_uniform_field() {
    let rgb = [31u8, 97, 181];
    let src = rgb.repeat(12);
    let out = render(&src, (4, 3), (12, 9), 1);
    assert!(out
        .as_chunks::<3>()
        .0
        .iter()
        .all(|p| p.iter().zip(rgb).all(|(&v, e)| v.abs_diff(e) <= 1)));
}

#[test]
fn edge_clamp_and_flat_regions() {
    let (w, h, ow, oh) = (12usize, 8usize, 30usize, 20usize);
    let src: Vec<u8> = (0..h)
        .flat_map(|_| (0..w).flat_map(|x| [if x < 6 { 60 } else { 190 }; 3]))
        .collect();
    for y in 0..oh {
        for x in 0..ow {
            let color = easu(&src, w, h, ow, oh, x, y);
            assert!(color
                .into_iter()
                .all(|v| ((60.0 / 255.0) - 1e-6..=(190.0 / 255.0) + 1e-6).contains(&v)));
        }
    }
    let output = render(&src, (w, h), (ow, oh), 1);
    // RCAS may legitimately sharpen around the edge; away from the edge the
    // field must stay flat. EASU (tested above) never leaves the source range.
    for y in 0..oh {
        for x in 0..ow {
            let expected = if x < 8 {
                Some(60u8)
            } else if x >= 22 {
                Some(190u8)
            } else {
                None
            };
            if let Some(expected) = expected {
                assert!(output[(y * ow + x) * 3..(y * ow + x + 1) * 3]
                    .iter()
                    .all(|&v| v.abs_diff(expected) <= 2));
            }
        }
    }
}
