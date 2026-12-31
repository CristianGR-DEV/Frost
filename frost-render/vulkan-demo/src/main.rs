mod confidence_checks;
mod flow_checks;
mod sequential_checks;
use frost_render::{midpoint, Outcome};
use frost_vulkan_demo::gpu;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn pattern(offset: usize) -> Vec<u8> {
    (0..512)
        .flat_map(|i| {
            let x = (i % 32 + 32 - offset) % 32;
            [((x * x * 7 + x * 23 + i / 32 * 31) % 251) as u8; 3]
        })
        .collect()
}

// CLI-only coordination. Do not start a benchmark batch alongside the
// desktop overlay or its Rust test harness, even during idle gaps.
fn check_desktop() -> Result<()> {
    use std::{fs, os::unix::fs::MetadataExt};
    let uid = fs::metadata("/proc/self")?.uid();
    for proc in fs::read_dir("/proc")?.flatten() {
        if proc.file_name().to_string_lossy().parse::<u32>().is_err()
            || !proc.metadata().is_ok_and(|m| m.uid() == uid)
        {
            continue;
        }
        let Ok(name) = fs::read_to_string(proc.path().join("comm")) else {
            continue;
        };
        if name.starts_with("frost_desktop") || name.starts_with("frost-desktop") {
            return Err("Frost Desktop active, benchmark paused".into());
        }
    }
    Ok(())
}

fn suite(device: &mut gpu::Gpu) -> Result<()> {
    check_desktop()?;
    let a = pattern(0);
    let b = pattern(2);
    let target = pattern(1);
    let mut check =
        |label: &str, first: &[u8], second: &[u8], w, h, r, truth: Option<Outcome>| -> Result<()> {
            let cpu =
                midpoint(first, second, w, h, r).map_err(|e| format!("{label}: CPU {e:?}"))?;
            let (gpu, _) = device.midpoint(first, second, w, h, r)?;
            if gpu != cpu {
                return Err(format!("{label}: CPU mismatch").into());
            }
            if truth.as_ref().is_some_and(|expected| *expected != gpu) {
                return Err(format!("{label}: synthetic mismatch").into());
            }
            let status = match gpu {
                Outcome::Skip => "Skip",
                Outcome::Generated(_) => "Generated",
            };
            println!(
                "{label} {w}x{h} r={r}: {status}, CPU exact{}",
                if truth.is_some() {
                    ", expected exact"
                } else {
                    ""
                }
            );
            Ok(())
        };
    check(
        "translation +2",
        &a,
        &b,
        32,
        16,
        3,
        Some(Outcome::Generated(target)),
    )?;
    check(
        "static",
        &a,
        &a,
        32,
        16,
        3,
        Some(Outcome::Generated(a.clone())),
    )?;
    let mut diagonal = b.clone();
    diagonal.rotate_right(2 * 32 * 3);
    check("diagonal", &a, &diagonal, 32, 16, 2, None)?;
    let mut occluded = [10; 297];
    occluded[..27].fill(240);
    check("partial tiles", &[10; 297], &occluded, 9, 11, 8, None)?;
    check(
        "single",
        &[0, 12, 249],
        &[1, 16, 255],
        1,
        1,
        8,
        Some(Outcome::Generated(vec![1, 14, 252])),
    )?;
    check("cut", &[0; 192], &[255; 192], 8, 8, 2, Some(Outcome::Skip))?;
    check(
        "chroma cut",
        &[255, 0, 0].repeat(64),
        &[0, 131, 0].repeat(64),
        8,
        8,
        2,
        Some(Outcome::Skip),
    )?;
    let ramp: Vec<u8> = (0..16).flat_map(|x| [x * 10, x * 6, 200 - x * 4]).collect();
    check("half pixel", &ramp[..45], &ramp[3..], 15, 1, 3, None)?;
    check(
        "two thirds",
        &[0; 9],
        &[0, 0, 0, 40, 40, 40, 41, 0, 0],
        3,
        1,
        0,
        Some(Outcome::Generated(vec![0, 0, 0, 20, 20, 20, 21, 0, 0])),
    )?;
    fractions(device)
}

fn fractions(device: &mut gpu::Gpu) -> Result<()> {
    for f in [3u32, 4] {
        let a = translated(32, 16, 0);
        let b = translated(32, 16, f as usize);
        let (frames, _) = device.intermediates(&a, &b, 32, 16, f as i32, f)?;
        if frames.len() != f as usize - 1 {
            return Err("invalid slot count".into());
        }
        for (i, frame) in frames.iter().enumerate() {
            if *frame != Outcome::Generated(translated(32, 16, i + 1)) {
                return Err(format!("translation slot {}/{f}", i + 1).into());
            }
        }
        // One-pixel displacement on a linear ramp. Both sampling and temporal
        // weighting use non-integral positions, including single-source edges.
        let ramp =
            |offset: u8| -> Vec<u8> { (0..15u8).flat_map(|x| [24 + 12 * x - offset; 3]).collect() };
        let (frames, _) = device.intermediates(&ramp(0), &ramp(12), 15, 1, 3, f)?;
        for (i, frame) in frames.iter().enumerate() {
            if *frame != Outcome::Generated(ramp(12 * (i as u8 + 1) / f as u8)) {
                return Err(format!("ramp slot {}/{f}", i + 1).into());
            }
        }
        let (fade, _) = device.intermediates(&[0; 3], &[36; 3], 1, 1, 0, f)?;
        for (i, frame) in fade.iter().enumerate() {
            if *frame != Outcome::Generated(vec![36 * (i as u8 + 1) / f as u8; 3]) {
                return Err("temporal weights".into());
            }
        }
        let (cut, _) = device.intermediates(&[0; 192], &[255; 192], 8, 8, 2, f)?;
        if cut.iter().any(|frame| *frame != Outcome::Skip) {
            return Err("cut generated".into());
        }
        println!("X{f}: translation, fractional ramp, weights and Skip exact");
    }
    let a = translated(17, 13, 0);
    let b = translated(17, 13, 2);
    let (frames, _) = device.intermediates(&a, &b, 17, 13, 3, 4)?;
    let (half, _) = device.midpoint(&a, &b, 17, 13, 3)?;
    if frames[1] != half || half != midpoint(&a, &b, 17, 13, 3).unwrap() {
        return Err("2/4 differs from X2".into());
    }
    for factor in [0, 1, 5, u32::MAX] {
        if device.intermediates(&a, &b, 17, 13, 3, factor).is_ok() {
            return Err("invalid factor accepted".into());
        }
    }
    println!("2/4 = X2 = CPU on partial tiles, invalid factors rejected");
    adaptive(device)?;
    // Match the desktop caller on the same tiny, known pair.
    device.set_live();
    if device.midpoint(&a, &b, 17, 13, 3)?.0 != half {
        return Err("live midpoint mismatch or GPU busy".into());
    }
    println!("set_live + midpoint exact");
    Ok(())
}
// Sample the same deterministic RGB field at three horizontal offsets.
// Neither input nor the expected image depends on the motion estimator.
fn translated(w: usize, h: usize, offset: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let u = (x + w - offset) % w;
            rgb.extend([
                ((u * u * 7 + u * 23 + y * 31) % 251) as u8,
                ((u * 13 + y * y * 3 + u * y) % 253) as u8,
                ((u * 41 + y * 19 + u * u * 11) % 255) as u8,
            ]);
        }
    }
    rgb
}

fn adaptive(device: &mut gpu::Gpu) -> Result<()> {
    let a = translated(32, 16, 0);
    let b = translated(32, 16, 5);
    for ratios in [[(1, 5), (2, 5), (3, 5)], [(2, 10), (3, 5), (4, 5)]] {
        let (frames, _) = device.at_fractions(&a, &b, 32, 16, 8, &ratios)?;
        for (frame, (n, d)) in frames.into_iter().zip(ratios) {
            if frame != Outcome::Generated(translated(32, 16, (5 * n / d) as usize)) {
                return Err("fifths translation".into());
            }
        }
    }
    let ramp =
        |offset: u8| -> Vec<u8> { (0..13u8).flat_map(|x| [20 + 15 * x - offset; 3]).collect() };
    let ratios = [(1, 5), (1, 3), (4, 5)];
    let (frames, _) = device.at_fractions(&ramp(0), &ramp(15), 13, 1, 8, &ratios)?;
    for (frame, (n, d)) in frames.into_iter().zip(ratios) {
        if frame != Outcome::Generated(ramp((15 * n / d) as u8)) {
            return Err("mixed ramp".into());
        }
    }
    let edge = [(1, 2880), (1, 2), (2879, 2880)];
    let (frames, _) = device.at_fractions(&[255; 3], &[255; 3], 1, 1, 8, &edge)?;
    if frames
        != [
            Outcome::Generated(vec![255; 3]),
            Outcome::Generated(vec![255; 3]),
            Outcome::Generated(vec![255; 3]),
        ]
    {
        return Err("maximum denominator".into());
    }
    let (cut, _) = device.at_fractions(&[0; 3], &[255; 3], 1, 1, 8, &edge)?;
    if cut != [Outcome::Skip, Outcome::Skip, Outcome::Skip] {
        return Err("adaptive cut".into());
    }
    if device
        .at_fractions(&a, &b, 32, 16, 3, &[(1, 2), (2, 4)])
        .is_ok()
    {
        return Err("duplicate accepted".into());
    }
    println!(
        "Adaptive: fifths, mixed ramp, maximum denominator, Skip and duplicate rejection exact"
    );
    Ok(())
}

// The synthetic field translates by two pixels. Sample the field directly
// at x - 2*k/d with wraparound and integer linear interpolation.
fn truth(a: &[u8], w: usize, k: u32, d: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len());
    for row in a.chunks_exact(3 * w) {
        for x in 0..w {
            let u = (x + w) * d as usize - 2 * k as usize;
            let left = (u / d as usize) % w;
            let f = u as u32 % d;
            for c in 0..3 {
                let p = u32::from(row[3 * left + c]);
                let q = u32::from(row[3 * ((left + 1) % w) + c]);
                out.push(((p * (d - f) + q * f + d / 2) / d) as u8);
            }
        }
    }
    out
}

fn scale(device: &mut gpu::Gpu, factors: &[u32]) -> Result<()> {
    for (w, h) in [(1280, 720), (1920, 1080), (2560, 1440)] {
        let a = translated(w, h, 0);
        let b = translated(w, h, 2);
        for &factor in factors {
            let expected: Vec<_> = (1..factor)
                .map(|k| Outcome::Generated(truth(&a, w, k, factor)))
                .collect();
            let mut times = [0.0; 3];
            let mut wall = [0.0; 3];
            for i in 0..3 {
                std::thread::sleep(std::time::Duration::from_millis(650));
                check_desktop()?;
                let start = std::time::Instant::now();
                let (frames, ms) = device.intermediates(&a, &b, w, h, 3, factor)?;
                wall[i] = start.elapsed().as_secs_f64() * 1000.0;
                if frames != expected {
                    return Err(format!("{w}x{h} X{factor} incorrect output").into());
                }
                times[i] = ms;
                println!(
                    "{w}x{h} X{factor} #{} exact, GPU {ms:.4} ms, call {:.4} ms",
                    i + 1,
                    wall[i]
                );
            }
            times.sort_by(f64::total_cmp);
            wall.sort_by(f64::total_cmp);
            println!(
                "{w}x{h} X{factor} median GPU {:.4} ms, call {:.4} ms",
                times[1], wall[1]
            );
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--list-adapters" => {
            let (devices, rejected) = gpu::adapters()?;
            for reason in rejected {
                println!("FG incompatible: {reason}");
            }
            for info in &devices {
                let status = if devices.iter().filter(|a| a.key == info.key).count() != 1 {
                    "FG desactivada: identidad ambigua".to_owned()
                } else {
                    match gpu::preflight(info) {
                        Ok(()) => "FG: comprobación inicial superada".to_owned(),
                        Err(e) => format!("FG desactivada: {e}"),
                    }
                };
                println!("{} / {} FROST_OPTICAL_KEY={} {status}", info.name, info.driver, info.key);
            }
            if devices.is_empty() {
                println!("Sin adaptadores Vulkan compatibles para FG");
            }
            Ok(())
        }
        [] => gpu::run(suite),
        [flag] if flag == "--sequential" => gpu::run(sequential_checks::small),
        [flag] if flag == "--sequential-scale" => gpu::run(sequential_checks::bench),
        [flag] if flag == "--confidence" => gpu::run(confidence_checks::small),
        [flag] if flag == "--flow" => gpu::run(flow_checks::small),
        [flag] if flag == "--flow-scale" => gpu::run(flow_checks::bench),
        [flag] if flag == "--scale" => gpu::run(|gpu| scale(gpu, &[2])),
        [flag] if flag == "--multi" => gpu::run(|gpu| scale(gpu, &[3, 4])),
        _ => Err(
            "usage: frost-vulkan-demo [--list-adapters|--scale|--multi|--flow|--flow-scale|--confidence|--sequential|--sequential-scale]".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_dimensions() {
        for (w, h) in [
            (0, 1),
            (1, 0),
            (usize::MAX, 1),
            (1, usize::MAX),
            (2561, 16),
            (1, 1441),
        ] {
            assert!(gpu::validate(&[], &[], w, h, 1).is_err());
        }
    }
    #[test]
    fn length_and_radius() {
        for r in [-1, 9] {
            assert!(gpu::validate(&[0; 3], &[0; 3], 1, 1, r).is_err())
        }
        assert!(gpu::validate(&[0; 2], &[0; 3], 1, 1, 0).is_err());
        assert!(gpu::validate(&[0; 3], &[0; 4], 1, 1, 0).is_err());
        assert!(gpu::validate(&pattern(0), &pattern(2), 32, 16, 8).is_ok());
    }
    #[test]
    fn scale_limits() {
        let large = vec![0; 2560 * 1440 * 3];
        assert!(gpu::validate(&large, &large, 2560, 1440, 3).is_ok());
        assert!(gpu::validate(&large, &large, 2560, 1440, 4).is_err());
        let frame = vec![0; 1920 * 1080 * 3];
        assert!(gpu::validate(&frame, &frame, 1920, 1080, 3).is_ok());
        assert!(gpu::validate(&frame, &frame, 1920, 1080, 4).is_err());
        assert!(gpu::validate(&frame, &frame, 2880, 720, 1).is_err());
        assert!(gpu::validate(&frame, &frame, 1080, 1920, 1).is_err());
    }
    #[test]
    fn reject_incomplete() {
        assert!(gpu::decode(&[]).is_err());
        assert!(gpu::decode(&[2 << 24, 2 << 24, 0]).is_err());
        assert!(gpu::decode(&[3 << 24]).is_err());
        assert_eq!(gpu::decode(&[1 << 24]).unwrap(), Outcome::Skip);
    }
    #[test]
    #[ignore = "requires idle compatible GPU with load monitoring; optional sequential benchmark"]
    fn sequential_hardware_benchmark() -> Result<()> {
        gpu::run(sequential_checks::bench)
    }
    #[test]
    #[ignore = "requires idle compatible GPU with load monitoring; optional sequential fixtures"]
    fn sequential_hardware() -> Result<()> {
        gpu::run(sequential_checks::small)
    }
    #[test]
    #[ignore = "requires idle compatible GPU with load monitoring; optional flow-scale measurement"]
    fn flow_scale_hardware_benchmark() -> Result<()> {
        gpu::run(flow_checks::bench)
    }
    #[test]
    #[ignore = "requires idle compatible GPU with load monitoring; optional confidence tests"]
    fn confidence_hardware() -> Result<()> {
        gpu::run(confidence_checks::small)
    }
    #[test]
    #[ignore = "requires idle compatible GPU with load monitoring"]
    fn hardware() -> Result<()> {
        gpu::run(suite)
    }
}
