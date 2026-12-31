use super::*;
use frost_render::scaling as cpu;
use Filter::*;
use Layout::*;

#[test]
fn rejects_bad_inputs_before_vulkan() {
    let make = |i, o, g| Config::new(i, o, Bilinear, Fit, g);
    assert_eq!(make((0, 1), (3, 3), 0), Err(Error::Dimensions));
    assert_eq!(make((2, 2), (u32::MAX, 1), 0), Err(Error::Dimensions));
    assert_eq!(make((1, 1), (2, 2), 17), Err(Error::Sharpness));
    assert_eq!(make((1, 1), (4096, 4096), 1), Err(Error::WorkBudget));
    assert_eq!(
        Config::new((5, 2), (4, 7), Nearest, Integer, 0),
        Err(Error::IntegerTooSmall)
    );
    let cfg = make((1, 1), (2, 2), 0).unwrap();
    assert_eq!(cfg.check(&[0; 4], &[0; 12]), Err(Error::Length));
    assert_eq!(cfg.check(&[0; 3], &[0; 11]), Err(Error::Length));
}

#[test]
fn viewport_and_budget() {
    assert_eq!(
        Config::new((640, 480), (2560, 1440), Bilinear, Fit, 8)
            .unwrap()
            .viewport(),
        [320, 0, 1920, 1440]
    );
    assert_eq!(
        Config::new((1920, 1080), (2560, 1440), Bilinear, Fit, 16)
            .unwrap()
            .viewport(),
        [0, 0, 2560, 1440]
    );
    assert_eq!(
        Config::new((3, 2), (11, 11), Nearest, Integer, 0)
            .unwrap()
            .viewport(),
        [1, 2, 9, 6]
    );
}

// Host emulation of integer GLSL arithmetic. This does not execute SPIR-V.
fn emulate(config: Config, src: &[u8], dst: &mut [u8]) {
    let [w, h, ow, oh, x0, y0, rw, rh, linear, gain] = config.0.map(|v| v as i32);
    let coord = |pos: i32, size: i32, extent: i32| {
        let n = (2 * pos.clamp(0, extent - 1) + 1) * size;
        let d = 2 * extent;
        if linear == 0 {
            (n / d, 0)
        } else {
            (
                (n + extent) / d - 1,
                (((n + extent) % d) * 256 + extent) / d,
            )
        }
    };
    dst.fill(0);
    for y in 0..rh {
        for x in 0..rw {
            for c in 0..3 {
                let read = |i: i32, j: i32| {
                    src[((j.clamp(0, h - 1) * w + i.clamp(0, w - 1)) * 3 + c) as usize] as i32
                };
                let scale = |u, v| {
                    let (i, a) = coord(u, w, rw);
                    let (j, b) = coord(v, h, rh);
                    let row = |k| read(i, k) * (256 - a) + read(i + 1, k) * a;
                    (row(j) * (256 - b) + row(j + 1) * b + 32768) / 65536
                };
                let center = scale(x, y);
                let sum = scale(x - 1, y) + scale(x + 1, y) + scale(x, y - 1) + scale(x, y + 1);
                let value = (64 * center + gain * (4 * center - sum) + 32) / 64;
                dst[(((y + y0) * ow + x + x0) * 3 + c) as usize] = value.clamp(0, 255) as u8;
            }
        }
    }
    assert_eq!(dst.len(), (ow * oh * 3) as usize);
}

fn compare(device: Option<usize>) {
    for (input, output, f, l, gain) in [
        ((3, 2), (11, 11), Nearest, Integer, 0),
        ((7, 5), (11, 9), Nearest, Stretch, 9),
        ((5, 4), (12, 7), Bilinear, Fit, 8),
        ((1, 1), (3, 9), Bilinear, Stretch, 16),
        ((8, 6), (12, 9), Bilinear, Fit, 0),
        ((48, 27), (64, 36), Bilinear, Fit, 13),
        ((13, 8), (5, 7), Bilinear, Fit, 1),
    ] {
        let cfg = Config::new(input, output, f, l, gain).unwrap();
        let size = |(x, y): (u32, u32)| (x as usize, y as usize);
        let filter = match f {
            Nearest => cpu::Filter::Nearest,
            Bilinear => cpu::Filter::Bilinear,
        };
        let layout = match l {
            Fit => cpu::Layout::Fit,
            Integer => cpu::Layout::Integer,
            Stretch => cpu::Layout::Stretch,
        };
        let mut plan = cpu::Plan::new(
            size(input),
            size(output),
            filter,
            layout,
            gain as f32 / 16.0,
        )
        .unwrap();
        let mut scaler = device.map(|index| Scaler::new(cfg, index).unwrap());
        for seed in [11, 97] {
            let src: Vec<u8> = (0..cfg.input_len())
                .map(|i| (i * seed + i / 13) as u8)
                .collect();
            let mut reference = vec![0; cfg.output_len()];
            let mut result = vec![255; cfg.output_len()];
            plan.render(&src, &mut reference).unwrap();
            if let Some(s) = &mut scaler {
                s.render(&src, &mut result).unwrap();
            } else {
                emulate(cfg, &src, &mut result);
            }
            assert_eq!(reference, result, "{cfg:?}");
        }
    }
}

#[test]
fn math_matches_plan() {
    compare(None);
}

#[test]
#[ignore = "real Vulkan dispatch requires an explicit idle device"]
fn vulkan_matches_plan() {
    let index = std::env::var("FROST_VK_DEVICE")
        .expect("set device index")
        .parse()
        .unwrap();
    compare(Some(index));
}

#[test]
#[ignore = "explicit short GPU profile with timestamp queries"]
fn profile_scale() {
    let index = std::env::var("FROST_VK_DEVICE").unwrap().parse().unwrap();
    for (w, h, ow, oh) in [
        (1280, 720, 1920, 1080),
        (1920, 1080, 2560, 1440),
        (1280, 720, 2560, 1440),
    ] {
        for gain in [0, 8] {
            let cfg = Config::new((w, h), (ow, oh), Bilinear, Fit, gain).unwrap();
            let src: Vec<u8> = (0..cfg.input_len())
                .map(|i| (i * 37 + i / 17) as u8)
                .collect();
            let mut reference = vec![0; cfg.output_len()];
            let mut result = vec![0; cfg.output_len()];
            let mut plan = cpu::Plan::new(
                (w as usize, h as usize),
                (ow as usize, oh as usize),
                cpu::Filter::Bilinear,
                cpu::Layout::Fit,
                gain as f32 / 16.0,
            )
            .unwrap();
            plan.render(&src, &mut reference).unwrap();
            let mut scaler = Scaler::new(cfg, index).unwrap();
            assert_eq!(scaler.render(&src[1..], &mut result), Err(Error::Length));
            assert_eq!(scaler.render(&src, &mut result[1..]), Err(Error::Length));
            scaler.render(&src, &mut result).unwrap();
            let mut total = [0.0; 3];
            let mut gpu = [0.0; 3];
            for i in 0..3 {
                let start = std::time::Instant::now();
                scaler.render(&src, &mut result).unwrap();
                total[i] = start.elapsed().as_secs_f64() * 1000.0;
                gpu[i] = scaler.dispatch_ms().unwrap();
            }
            let max_error = result
                .iter()
                .zip(&reference)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap();
            total.sort_by(f64::total_cmp);
            gpu.sort_by(f64::total_cmp);
            println!("{w}x{h} -> {ow}x{oh} gain {gain}/16 max error {max_error} GPU {:.3} ms total {:.3} ms",gpu[1],total[1]);
            assert_eq!(max_error, 0);
        }
    }
}

#[test]
#[ignore = "explicit FSR1 Vulkan dispatch requires an idle device"]
fn fsr1_fixtures() {
    let index = std::env::var("FROST_VK_DEVICE").unwrap().parse().unwrap();
    // Fit produces four-pixel pillarbox bars on each side.
    let (w, h, ow, oh) = (4usize, 4usize, 16usize, 8usize);
    for stops in [0, 1, 4] {
        let mut scaler =
            Fsr1Scaler::new((w as u32, h as u32), (ow as u32, oh as u32), stops, index).unwrap();
        assert_eq!(scaler.resources().viewport, [4, 0, 8, 8]);
        let mut result = vec![171; ow * oh * 3];
        for rgb in [[0, 0, 0], [255, 255, 255], [43, 107, 223]] {
            let frame = rgb.repeat(w * h);
            scaler.render(&frame, &mut result).unwrap();
            for y in 0..oh {
                for x in 0..ow {
                    let i = 3 * (y * ow + x);
                    let want = if (4..12).contains(&x) { rgb } else { [0, 0, 0] };
                    for channel in 0..3 {
                        assert!(
                            result[i + channel].abs_diff(want[channel]) <= 1,
                            "constant: stops {stops}, x {x}, y {y}, {:?} != {want:?}",
                            &result[i..i + 3]
                        );
                    }
                }
            }
        }
        let grad: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [(x * 85) as u8, (y * 85) as u8, 77]))
            .collect();
        scaler.render(&grad, &mut result).unwrap();
        // Spatial orientation and clamped edges, independent of exact float
        // rounding. Red increases along x, green along y.
        let pixel =
            |x: usize, y: usize| -> &[u8] { &result[3 * (y * ow + x)..3 * (y * ow + x) + 3] };
        assert!(pixel(4, 4)[0] < 40 && pixel(11, 4)[0] > 215);
        assert!(pixel(8, 0)[1] < 40 && pixel(8, 7)[1] > 215);
        assert!(result.as_chunks::<3>().0.iter().enumerate().all(|(i, p)| {
            if (4..12).contains(&(i % ow)) {
                p[2].abs_diff(77) <= 10
            } else {
                *p == [0, 0, 0]
            }
        }));
        let original_result = result.clone();
        let other: Vec<_> = grad.iter().map(|&x| 255 - x).collect();
        scaler.render(&other, &mut result).unwrap();
        assert_ne!(original_result, result);
        assert_eq!(scaler.render(&grad[1..], &mut result), Err(Error::Length));
        assert_eq!(scaler.render(&grad, &mut result[1..]), Err(Error::Length));
        scaler.render(&grad, &mut result).unwrap();
        assert_eq!(
            original_result, result,
            "persistent buffers produce repeatable output"
        );
    }
    // A diagonal hard edge should give a distinct edge-adaptive result, not a
    // relabeled linear filter.
    let (w, h, ow, oh) = (16usize, 16usize, 32usize, 32usize);
    let frame: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| [if x > y { 255 } else { 0 }; 3]))
        .collect();
    let mut fsr = Fsr1Scaler::new((w as u32, h as u32), (ow as u32, oh as u32), 1, index).unwrap();
    let mut output = vec![0; ow * oh * 3];
    fsr.render(&frame, &mut output).unwrap();
    let mut bilinear = vec![0; ow * oh * 3];
    cpu::Plan::new(
        (w, h),
        (ow, oh),
        cpu::Filter::Bilinear,
        cpu::Layout::Fit,
        0.0,
    )
    .unwrap()
    .render(&frame, &mut bilinear)
    .unwrap();
    assert_ne!(output, bilinear);
}

#[test]
#[ignore = "explicit short FSR1 profile requires an idle device"]
fn profile_fsr1() {
    use crate::fsr1_plan::Precision;
    let index = std::env::var("FROST_VK_DEVICE").unwrap().parse().unwrap();
    let devices = enumerate_devices().unwrap();
    let info = devices.iter().find(|d| d.index == index).unwrap();
    println!("explicit Vulkan adapter: {} (vendor {:#06x}, device {:#06x}), advisory local available {:?} B",info.name,info.vendor_id,info.device_id,info.estimated_device_local_available);
    for (w, h, ow, oh) in [
        (1280, 720, 1920, 1080),
        (1920, 1080, 2560, 1440),
        (1280, 720, 2560, 1440),
    ] {
        let frame: Vec<u8> = (0..w * h * 3).map(|i| (i * 37 + i / 17) as u8).collect();
        let mut full_result: Option<Vec<u8>> = None;
        for precision in [Precision::Fp32, Precision::PackedF16] {
            let estimate = Fsr1Scaler::estimate((w, h), (ow, oh), 1, precision).unwrap();
            assert!(info.supports_estimate(estimate));
            let mut scaler =
                Fsr1Scaler::new_with_precision((w, h), (ow, oh), 1, precision, index).unwrap();
            let mut result = vec![0; scaler.output_len()];
            scaler.render(&frame, &mut result).unwrap();
            let baseline = result.clone();
            let mut total = [0.0; 3];
            let mut gpu = [0.0; 3];
            for i in 0..3 {
                let start = std::time::Instant::now();
                scaler.render(&frame, &mut result).unwrap();
                total[i] = start.elapsed().as_secs_f64() * 1000.0;
                gpu[i] = scaler.inner.dispatch_ms().unwrap();
                assert_eq!(result, baseline);
            }
            total.sort_by(f64::total_cmp);
            gpu.sort_by(f64::total_cmp);
            println!("FSR1 {w}x{h} -> {ow}x{oh} {precision:?} stops1: GPU {:.3}ms total {:.3}ms, logical bytes {}",gpu[1],total[1],estimate.total_bytes());
            if let Some(full) = &full_result {
                let errors = full.iter().zip(&result).map(|(&a, &b)| a.abs_diff(b));
                let max = errors.clone().max().unwrap();
                let mae = errors.map(u64::from).sum::<u64>() as f64 / result.len() as f64;
                println!("compact vs full max {max}, MAE {mae:.4}");
                assert!(max <= 3 && mae <= 0.3);
            } else {
                full_result = Some(result);
            }
        }
    }
}

#[test]
#[ignore = "explicit FSR1 quality comparison needs idle Vulkan"]
fn fsr1_reference_and_compact() {
    use crate::fsr1_plan::Precision;
    let index = std::env::var("FROST_VK_DEVICE").unwrap().parse().unwrap();
    // Distinct aspect ratio, odd sizes, edge/ramp/diagonal & mixed color.
    let (w, h, ow, oh) = (9usize, 7usize, 23usize, 15usize);
    for stops in [0u8, 1, 4] {
        let mut full =
            Fsr1Scaler::new((w as u32, h as u32), (ow as u32, oh as u32), stops, index).unwrap();
        let mut compact = Fsr1Scaler::new_with_precision(
            (w as u32, h as u32),
            (ow as u32, oh as u32),
            stops,
            Precision::PackedF16,
            index,
        )
        .unwrap();
        assert_eq!(
            compact.resources().intermediate_bytes * 2,
            full.resources().intermediate_bytes
        );
        let mut a = vec![0; ow * oh * 3];
        let mut b = vec![0; ow * oh * 3];
        for pattern in 0..4 {
            let frame: Vec<u8> = (0..h)
                .flat_map(|y| {
                    (0..w).flat_map(move |x| match pattern {
                        0 => [(30 + x * 20) as u8, (40 + y * 23) as u8, 93],
                        1 => [if x > y { 218 } else { 45 }; 3],
                        2 => [if x == 4 && y == 3 { 232 } else { 35 }, 81, 141],
                        _ => [
                            ((x * 31 + y * 23) % 200 + 20) as u8,
                            ((x * 73 + y * 37) % 200 + 20) as u8,
                            ((x * 11 + y * 59) % 200 + 20) as u8,
                        ],
                    })
                })
                .collect();
            let reference = crate::fsr1_reference::render(&frame, (w, h), (ow, oh), stops);
            full.render(&frame, &mut a).unwrap();
            compact.render(&frame, &mut b).unwrap();
            let errors = |x: &[u8], y: &[u8]| {
                let errors = x.iter().zip(y).map(|(&l, &r)| l.abs_diff(r));
                (
                    errors.clone().max().unwrap(),
                    errors.map(u64::from).sum::<u64>() as f64 / x.len() as f64,
                )
            };
            let (ref_max, ref_mae) = errors(&reference, &a);
            let (compact_max, compact_mae) = errors(&a, &b);
            println!("pattern {pattern} stops {stops}: reference max {ref_max} MAE {ref_mae:.4}; compact max {compact_max} MAE {compact_mae:.4}");
            assert!(ref_max <= 3 && ref_mae <= 0.3);
            assert!(compact_max <= 3 && compact_mae <= 0.3);
            // Both states must still be reusable after alternate inputs.
            let repeat = b.clone();
            compact.render(&frame, &mut b).unwrap();
            assert_eq!(repeat, b);
        }
    }
}

#[test]
fn fsr1_memory_at_qhd() {
    use crate::fsr1_plan::Precision;
    let estimate = |p| Fsr1Scaler::estimate((1920, 1080), (2560, 1440), 1, p).unwrap();
    let a = estimate(Precision::Fp32);
    let b = estimate(Precision::PackedF16);
    assert_eq!(a.intermediate_device_bytes, 58_982_400);
    assert_eq!(b.intermediate_device_bytes, 29_491_200);
    assert_eq!(a.input_rgb_bytes, b.input_rgb_bytes);
    assert_eq!(a.output_rgb_bytes, b.output_rgb_bytes);
    assert_eq!(a.total_bytes() - b.total_bytes(), 29_491_200);
}
