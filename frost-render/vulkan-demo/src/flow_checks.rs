use super::{check_desktop, translated, Result};
use frost_render::Outcome;
use frost_vulkan_demo::gpu::{FlowMode::*, FlowOptions, FlowScale::*, Gpu};

fn modes() -> [FlowOptions; 6] {
    [
        (Full, Quality),
        (Half, Performance),
        (Half, Quality),
        (ThreeQuarters, Performance),
        (ThreeQuarters, Quality),
        (Full, Performance),
    ]
    .map(|(scale, mode)| FlowOptions { scale, mode })
}

// Every fourth 8-row strip is stationary. The neighbouring strip in the
// same 16x16 tile moves. Each source and truth are constructed separately.
fn mixed(w: usize, h: usize, shift: usize) -> Vec<u8> {
    let mut moving = translated(w, h, shift);
    for (y, row) in moving.chunks_exact_mut(w * 3).enumerate() {
        if y / 8 % 4 == 0 {
            row.rotate_left(shift * 3);
        }
    }
    moving
}
fn mae(frame: &Outcome, truth: &[u8]) -> Result<Option<f64>> {
    let Outcome::Generated(rgb) = frame else {
        return Ok(None);
    };
    if rgb.len() != truth.len() {
        return Err("flow output dimensions changed".into());
    }
    let sum: u64 = rgb
        .iter()
        .zip(truth)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    Ok(Some(sum as f64 / truth.len() as f64))
}
fn metric(value: Option<f64>) -> String {
    value.map_or_else(|| "Skip".into(), |v| format!("{v:.5}"))
}
pub fn small(gpu: &mut Gpu) -> Result<()> {
    let (w, h) = (64, 48);
    let a = translated(w, h, 0);
    for options in modes() {
        check_desktop()?;
        let edge = translated(19, 17, 0);
        let (frames, _) = gpu.with_flow(
            &edge,
            &edge,
            (19, 17),
            3,
            &[(1, 5), (1, 2), (4, 5)],
            options,
        )?;
        if frames
            .iter()
            .any(|f| !matches!(f,Outcome::Generated(rgb) if rgb==&edge))
        {
            return Err("partial static".into());
        }
        let (cut, _) = gpu.with_flow(&[0; 768], &[255; 768], (16, 16), 3, &[(1, 2)], options)?;
        if cut != [Outcome::Skip] {
            return Err("flow cut".into());
        }
        let mut errors = Vec::new();
        for (dx, dy) in [(2, 0), (6, 0), (2, 2)] {
            let mut b = translated(w, h, dx);
            let mut target = translated(w, h, dx / 2);
            b.rotate_right(dy * w * 3);
            target.rotate_right(dy / 2 * w * 3);
            let (out, _) = gpu.with_flow(&a, &b, (w, h), 3, &[(1, 2)], options)?;
            let err = mae(&out[0], &target)?;
            if dy == 0 && (dx == 2 || options.scale == Half) && err != Some(0.0) {
                return Err(format!("{options:?}: dx={dx} error {err:?}").into());
            }
            if dy == 2 {
                // Both taps are unavailable in two opposing corners.
                let Outcome::Generated(rgb) = &out[0] else {
                    return Err("diagonal skipped".into());
                };
                for i in [w - 1, w * (h - 1)] {
                    target[i * 3..i * 3 + 3].copy_from_slice(&a[i * 3..i * 3 + 3]);
                }
                if rgb != &target {
                    return Err(format!("diagonal mismatch {options:?}").into());
                }
            }
            errors.push(metric(err));
        }
        let (out, _) = gpu.with_flow(&a, &mixed(w, h, 2), (w, h), 3, &[(1, 2)], options)?;
        let mixed_error = mae(&out[0], &mixed(w, h, 1))?;
        // Every stationary 8-row strip must be preserved exactly, even next
        // to a moving strip within the same coarse flow tile.
        let Outcome::Generated(rgb) = &out[0] else {
            return Err(format!("{options:?}: stationary strip skipped").into());
        };
        for y in (0..h).filter(|y| y / 8 % 4 == 0) {
            let row = y * w * 3..(y + 1) * w * 3;
            if rgb[row.clone()] != a[row] {
                return Err(format!("{options:?}: stationary pixels changed in row {y}").into());
            }
        }
        println!(
            "{options:?}: MAE dx2/dx6/diagonal {errors:?} mixed {}",
            metric(mixed_error)
        );
        if options == FlowOptions::default() && mixed_error != Some(0.0) {
            return Err("native mixed regression".into());
        }
    }
    let odd = translated(15, 9, 0);
    let b = translated(15, 9, 2);
    let phases = [(1, 3), (2, 3)];
    let (expected, _) = gpu.at_fractions(&odd, &b, 15, 9, 3, &phases)?;
    if gpu.with_flow(&odd, &b, (15, 9), 3, &phases, modes()[1])?.0 != expected {
        return Err("small fallback".into());
    }
    let (batch, _) = gpu.with_flow(&a, &translated(w, h, 6), (w, h), 3, &phases, modes()[2])?;
    if batch
        != [
            Outcome::Generated(translated(w, h, 2)),
            Outcome::Generated(translated(w, h, 4)),
        ]
    {
        return Err("fractional flow".into());
    }
    println!("Flow: static, partial edges, cut, fallback, X3 passed");
    Ok(())
}

pub fn bench(gpu: &mut Gpu) -> Result<()> {
    println!("Vulkan buffer allocation: {} bytes", gpu.allocation_bytes());
    for (w, h) in [(1920, 1080), (2560, 1440)] {
        let a = translated(w, h, 0);
        let b = mixed(w, h, 2);
        let target = mixed(w, h, 1);
        // Initial native and experimental calls at tiny size avoid charging
        // pipeline compilation to one of the measured modes.
        for options in &modes()[..2] {
            check_desktop()?;
            gpu.with_flow(&a[..768], &a[..768], (16, 16), 3, &[(1, 2)], *options)?;
        }
        // Touch all input/output pages once per resolution for comparable timings.
        std::thread::sleep(std::time::Duration::from_millis(650));
        check_desktop()?;
        gpu.with_flow(&a, &b, (w, h), 3, &[(1, 2)], FlowOptions::default())?;
        for options in modes() {
            let mut compute = [0.0f64; 3];
            let mut call = [0.0f64; 3];
            let mut without_limiter = [0.0f64; 3];
            let mut total_throttle = 0.0;
            let mut previous_error = None;
            let mut previous_capacity = 0;
            for i in 0..3 {
                std::thread::sleep(std::time::Duration::from_millis(650));
                check_desktop()?;
                let start = std::time::Instant::now();
                let (out, ms) = gpu.with_flow(&a, &b, (w, h), 3, &[(1, 2)], options)?;
                let wall = start.elapsed().as_secs_f64() * 1000.0;
                let throttle = gpu.last_limiter_wait_ms();
                compute[i] = ms;
                call[i] = wall;
                without_limiter[i] = (wall - throttle).max(0.0);
                total_throttle += throttle;
                let error = mae(&out[0], &target)?;
                if options == FlowOptions::default() && error != Some(0.0) {
                    return Err("native regression".into());
                }
                if i > 0 && error != previous_error {
                    return Err("flow fixture is not repeatable".into());
                }
                previous_error = error;
                previous_capacity = match &out[0] {
                    Outcome::Generated(rgb) => rgb.capacity(),
                    Outcome::Skip => 0,
                };
            }
            for values in [&mut compute, &mut call, &mut without_limiter] {
                values.sort_by(f64::total_cmp);
            }
            println!("{w}x{h} {options:?} GPU median {:.4} call median {:.4} without limiter {:.4} total limiter {:.4} MAE {} returned {} bytes",compute[1],call[1],without_limiter[1],total_throttle,metric(previous_error),previous_capacity);
        }
    }
    Ok(())
}
