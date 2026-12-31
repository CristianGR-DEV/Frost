use super::{check_desktop, translated, Result};
use frost_render::Outcome;
use frost_vulkan_demo::gpu::{
    ConfidenceOptions, FlowMode, FlowOptions, FlowScale, Gpu, InterpolationOptions, SkipReason,
};

fn assert_skip_batch(
    batch: &frost_vulkan_demo::gpu::ConfidenceBatch,
    reason: SkipReason,
    slots: usize,
) -> Result<()> {
    if batch.gpu_ms != 0.0
        || batch.slots.len() != slots
        || batch.slots.iter().any(|slot| {
            slot.outcome != Outcome::Skip
                || slot.reliable_pixels.is_some()
                || slot.skip_reason != Some(reason)
        })
    {
        return Err(format!("expected pre-dispatch {reason:?}: {batch:?}").into());
    }
    Ok(())
}

// Synthetic high-contrast one-pixel cross and solid HUD rectangle on an
// independently generated translating RGB background. Test interior edges,
// not unsupported isolated line endpoints or translucent elements.
fn ui_frame(w: usize, h: usize, offset: usize) -> Vec<u8> {
    let mut frame = translated(w, h, offset);
    for y in 0..h {
        for x in 0..w {
            if (x == w / 2 && y > 3 && y + 4 < h)
                || (y == h / 2 && x > 3 && x + 4 < w)
                || ((6..14).contains(&x) && (6..12).contains(&y))
            {
                frame[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
    }
    frame
}

pub fn small(gpu: &mut Gpu) -> Result<()> {
    check_desktop()?;
    let options = InterpolationOptions {
        flow: FlowOptions::default(),
        confidence: ConfidenceOptions::conservative(),
    };
    let (w, h) = (64, 48);
    let a = ui_frame(w, h, 0);
    let b = ui_frame(w, h, 2);
    assert_skip_batch(
        &gpu.with_confidence(&a, &a, (w, h), 3, &[(1, 3), (2, 3)], options)?,
        SkipReason::Repeated,
        2,
    )?;
    let cut_a = [240, 10, 5].repeat(w * h);
    let cut_b = [5, 240, 5].repeat(w * h);
    assert_skip_batch(
        &gpu.with_confidence(&cut_a, &cut_b, (w, h), 3, &[(1, 2)], options)?,
        SkipReason::SceneChange,
        1,
    )?;
    // Wrong geometry/time or out-of-range confidence cannot silently skip.
    let mut invalid = options;
    invalid.confidence.minimum_reliable_percent = Some(0);
    assert!(gpu
        .with_confidence(&a, &a, (w, h), 3, &[(1, 2)], invalid)
        .is_err());
    assert!(gpu
        .with_confidence(&a, &a, (w, h), 3, &[(0, 1)], options)
        .is_err());
    for flow in [
        FlowOptions::default(),
        FlowOptions {
            scale: FlowScale::Half,
            mode: FlowMode::Quality,
        },
    ] {
        check_desktop()?;
        let ui_options = InterpolationOptions {
            flow,
            confidence: ConfidenceOptions {
                minimum_reliable_percent: Some(50),
                ..options.confidence
            },
        };
        let batch = gpu.with_confidence(&a, &b, (w, h), 3, &[(1, 3), (2, 3)], ui_options)?;
        for slot in &batch.slots {
            let Outcome::Generated(rgb) = &slot.outcome else {
                return Err(format!("HUD fixture skipped: {:?}", slot.reliable_pixels).into());
            };
            if rgb.len() != a.len() || slot.reliable_pixels.is_none() || slot.skip_reason.is_some()
            {
                return Err("invalid HUD slot".into());
            }
            for (x, y) in (5..w - 5)
                .map(|x| (x, h / 2))
                .chain((5..h - 5).map(|y| (w / 2, y)))
                .chain((6..12).flat_map(|y| (6..14).map(move |x| (x, y))))
            {
                let i = (y * w + x) * 3;
                if rgb[i..i + 3] != a[i..i + 3] {
                    return Err(format!(
                        "{flow:?}: stable UI pixel ({x},{y}) changed: {:?}",
                        &rgb[i..i + 3]
                    )
                    .into());
                }
            }
        }
        println!(
            "{flow:?}: UI edges/box exact on two intermediate slots; reliable {:?}/{}",
            batch
                .slots
                .iter()
                .map(|s| s.reliable_pixels)
                .collect::<Vec<_>>(),
            w * h
        );
    }
    // Known occlusion/disocclusion at zero motion: a high-contrast patch
    // changes position. Legacy interpolation blends unrelated colors; the
    // optional policy must preserve the nearest endpoint at every change.
    let (w, h) = (32, 16);
    let rgb_frame = |x0: usize| {
        let mut frame = [20, 30, 40].repeat(w * h);
        for y in 4..8 {
            for x in x0..x0 + 8 {
                frame[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&[220, 230, 240]);
            }
        }
        frame
    };
    let a = rgb_frame(4);
    let b = rgb_frame(20);
    let phases = [(1, 3), (2, 3)];
    let baseline = gpu.at_fractions(&a, &b, w, h, 0, &phases)?.0;
    let protected = gpu.with_confidence(&a, &b, (w, h), 0, &phases, options)?;
    for (index, slot) in protected.slots.iter().enumerate() {
        let expected = if index == 0 { &a } else { &b };
        if slot.outcome != Outcome::Generated(expected.clone())
            || slot.reliable_pixels != Some(w * h - 64)
        {
            return Err(format!(
                "occlusion endpoint/metadata mismatch: {:?}",
                slot.reliable_pixels
            )
            .into());
        }
        if baseline[index] == slot.outcome {
            return Err("legacy occlusion does not differ".into());
        }
    }
    let strict = InterpolationOptions {
        confidence: ConfidenceOptions {
            minimum_reliable_percent: Some(90),
            ..options.confidence
        },
        ..options
    };
    let rejected = gpu.with_confidence(&a, &b, (w, h), 0, &phases, strict)?;
    if rejected.slots.iter().any(|slot| {
        slot.outcome != Outcome::Skip
            || slot.skip_reason != Some(SkipReason::LowConfidence)
            || slot.reliable_pixels != Some(w * h - 64)
    }) {
        return Err("strict confidence mismatch".into());
    }
    // Legacy result must remain identical after toggling the separate shader.
    if gpu.at_fractions(&a, &b, w, h, 0, &phases)?.0 != baseline {
        return Err("legacy regression after confidence toggle".into());
    }
    println!("Occlusion/disocclusion: exact nearest endpoints; 448/512 reliable; strict 90% skip; legacy unchanged; repeated/scene-cut early skip passed");
    Ok(())
}
