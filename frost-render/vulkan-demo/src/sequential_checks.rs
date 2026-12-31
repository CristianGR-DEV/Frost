use super::{check_desktop, translated, Result};
use frost_render::Outcome;
use frost_vulkan_demo::gpu::{
    CacheMiss, ConfidenceOptions, FlowMode, FlowOptions, FlowScale, Gpu, InterpolationOptions,
    SequentialBatch, SequentialPair, SkipReason, SourceFrame, SourceStamp, StreamKey, UploadStatus,
};

fn pair<'a>(
    stream: StreamKey,
    size: (usize, usize),
    first: (u64, &'a [u8]),
    second: (u64, &'a [u8]),
    reset_before: bool,
) -> SequentialPair<'a> {
    let source = |(id, rgb)| SourceFrame {
        stamp: SourceStamp {
            id,
            timestamp_ns: 1_000 + id * 33_333_333,
        },
        rgb,
    };
    SequentialPair {
        stream,
        size,
        first: source(first),
        second: source(second),
        reset_before,
    }
}
fn assert_status(batch: &SequentialBatch, status: UploadStatus, host_cached: bool) -> Result<()> {
    let expected = if !host_cached
        && !matches!(
            status,
            UploadStatus::NotUploaded | UploadStatus::UploadedBoth(CacheMiss::Reset)
        ) {
        UploadStatus::UploadedBoth(CacheMiss::UncachedMemory)
    } else {
        status
    };
    if batch.upload.status != expected {
        return Err(format!("expected {expected:?}; actual {:?}", batch.upload).into());
    }
    Ok(())
}

pub fn small(gpu: &mut Gpu) -> Result<()> {
    let size = (33, 17); // odd number of pixels, packed triplets straddle both frames
    let (w, h) = size;
    let mut host_cached = None;
    for (index, (flow, protect)) in [
        (FlowOptions::default(), false),
        (FlowOptions::default(), true),
        (
            FlowOptions {
                scale: FlowScale::Half,
                mode: FlowMode::Quality,
            },
            false,
        ),
        (
            FlowOptions {
                scale: FlowScale::Half,
                mode: FlowMode::Quality,
            },
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        check_desktop()?;
        let options = InterpolationOptions {
            flow,
            confidence: ConfidenceOptions {
                protect_ui: protect,
                avoid_ghosting: protect,
                ..ConfidenceOptions::default()
            },
        };
        let key = StreamKey {
            session: index as u64 + 1,
            epoch: 1,
        };
        let phases = [
            &[(1, 2)][..],
            &[(1, 3), (2, 3)][..],
            &[(1, 4), (1, 2), (3, 4)][..],
        ];
        let mut baseline = Vec::new();
        for (i, p) in phases.iter().enumerate() {
            let a = translated(w, h, i * 2);
            let b = translated(w, h, (i + 1) * 2);
            let out = gpu.with_confidence(&a, &b, size, 3, p, options)?;
            if out
                .slots
                .iter()
                .any(|slot| !matches!(slot.outcome, Outcome::Generated(_)))
            {
                return Err("sequential comparison fixture skipped".into());
            }
            baseline.push(out);
        }
        // Each iteration allocates and then releases caller input. A hit can
        // only come from GPU-owned data, not saved pointers or buffer lifetime.
        for (i, p) in phases.iter().enumerate() {
            let a = translated(w, h, i * 2);
            let b = translated(w, h, (i + 1) * 2);
            let actual = gpu.with_sequential(
                pair(key, size, (i as u64, &a), (i as u64 + 1, &b), false),
                3,
                p,
                options,
            )?;
            let cached = *host_cached.get_or_insert(actual.upload.cache_committed);
            assert_status(
                &actual,
                if i == 0 {
                    UploadStatus::UploadedBoth(CacheMiss::NoPriorPair)
                } else {
                    UploadStatus::ReusedSource
                },
                cached,
            )?;
            if actual.batch.slots.len() != p.len()
                || !actual
                    .batch
                    .slots
                    .iter()
                    .zip(&baseline[i].slots)
                    .all(|(a, b)| {
                        a.outcome == b.outcome
                            && a.reliable_pixels == b.reliable_pixels
                            && a.skip_reason == b.skip_reason
                    })
            {
                return Err(
                    format!("{flow:?}/{protect}: sequential output mismatch slot {i}").into(),
                );
            }
            if cached
                && i > 0
                && (actual.upload.uploaded_bytes != a.len()
                    || actual.upload.reused_bytes != a.len()
                    || actual.upload.compared_bytes != a.len())
            {
                return Err("sequential byte report mismatch".into());
            }
        }
        println!("{flow:?}, confidence={protect}: sequential X2/X3/X4 byte-exact to legacy, fresh caller buffers and alternating packed slots");
    }
    let cached = host_cached.unwrap();
    let options = InterpolationOptions::default();
    let p = &[(1, 2)];
    let key = StreamKey {
        session: 50,
        epoch: 1,
    };
    let a = translated(w, h, 0);
    let b = translated(w, h, 2);
    let c = translated(w, h, 4);
    let mut changed = b.clone();
    changed[0] ^= 1;
    let expected = gpu.with_confidence(&changed, &c, size, 3, p, options)?;
    gpu.reset_sequence();
    let first = gpu.with_sequential(pair(key, size, (1, &a), (2, &b), false), 3, p, options)?;
    assert_status(
        &first,
        UploadStatus::UploadedBoth(CacheMiss::NoPriorPair),
        cached,
    )?;
    let mismatch = gpu.with_sequential(
        pair(key, size, (2, &changed), (3, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &mismatch,
        UploadStatus::UploadedBoth(CacheMiss::ContentMismatch),
        cached,
    )?;
    if mismatch.batch.slots[0].outcome != expected.slots[0].outcome {
        return Err("same stamp with changed RGB was not rendered exactly".into());
    }
    let other_size = (h, w); // same allocation but different geometry
    let resized = gpu.with_sequential(
        pair(key, other_size, (3, &c), (4, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &resized,
        UploadStatus::UploadedBoth(CacheMiss::DifferentGeometry),
        cached,
    )?;
    let new_stream = StreamKey {
        session: 51,
        epoch: 1,
    };
    let session = gpu.with_sequential(
        pair(new_stream, other_size, (4, &c), (5, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &session,
        UploadStatus::UploadedBoth(CacheMiss::DifferentStream),
        cached,
    )?;
    let new_epoch = StreamKey {
        session: 51,
        epoch: 2,
    };
    let epoch = gpu.with_sequential(
        pair(new_epoch, other_size, (5, &c), (6, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &epoch,
        UploadStatus::UploadedBoth(CacheMiss::DifferentStream),
        cached,
    )?;
    let reset = gpu.with_sequential(
        pair(new_epoch, other_size, (6, &c), (7, &c), true),
        3,
        p,
        options,
    )?;
    assert_status(&reset, UploadStatus::UploadedBoth(CacheMiss::Reset), cached)?;
    // Any invalid call consumes prior reuse and cannot publish new metadata.
    if gpu
        .with_sequential(
            pair(new_epoch, other_size, (7, &c), (7, &c), false),
            3,
            p,
            options,
        )
        .is_ok()
    {
        return Err("invalid chronological pair accepted".into());
    }
    let recovered = gpu.with_sequential(
        pair(new_epoch, other_size, (7, &c), (8, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &recovered,
        UploadStatus::UploadedBoth(CacheMiss::NoPriorPair),
        cached,
    )?;
    // Early repeated skip loses cache without dispatch or upload.
    let conservative = InterpolationOptions {
        confidence: ConfidenceOptions::conservative(),
        ..options
    };
    let repeated = gpu.with_sequential(
        pair(new_epoch, other_size, (8, &c), (9, &c), false),
        3,
        p,
        conservative,
    )?;
    assert_status(&repeated, UploadStatus::NotUploaded, cached)?;
    if repeated.batch.slots[0].skip_reason != Some(SkipReason::Repeated)
        || repeated.upload.cache_committed
    {
        return Err("repeated cached source".into());
    }
    let recovered = gpu.with_sequential(
        pair(new_epoch, other_size, (9, &c), (10, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &recovered,
        UploadStatus::UploadedBoth(CacheMiss::NoPriorPair),
        cached,
    )?;
    // A non-dispatch legacy/error call also resets sequence ownership.
    gpu.at_fractions(&c, &c, h, w, 3, p)?;
    let legacy_reset = gpu.with_sequential(
        pair(new_epoch, other_size, (10, &c), (11, &c), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &legacy_reset,
        UploadStatus::UploadedBoth(CacheMiss::NoPriorPair),
        cached,
    )?;
    // A post-dispatch Skip must not commit even though inputs were uploaded.
    let black = vec![0; c.len()];
    let white = vec![255; c.len()];
    let cut = gpu.with_sequential(
        pair(new_epoch, other_size, (12, &black), (13, &white), false),
        3,
        p,
        options,
    )?;
    if cut.batch.slots[0].outcome != Outcome::Skip
        || cut.upload.cache_committed
        || cut.upload.uploaded_bytes != black.len() * 2
    {
        return Err("post-dispatch Skip cached source or incorrect upload report".into());
    }
    let recovered = gpu.with_sequential(
        pair(new_epoch, other_size, (13, &white), (14, &white), false),
        3,
        p,
        options,
    )?;
    assert_status(
        &recovered,
        UploadStatus::UploadedBoth(CacheMiss::NoPriorPair),
        cached,
    )?;
    println!("Sequential cache: same stamp mutated, equal-area resize, different session/epoch, reset, invalid pair, early and late skip, legacy invalidation passed; host_cached={cached}");
    Ok(())
}

pub fn bench(gpu: &mut Gpu) -> Result<()> {
    let options = InterpolationOptions::default();
    let p = &[(1, 2)];
    // Warm both normal/swapped native shaders at tiny resolution; no timing.
    let key = StreamKey {
        session: 100,
        epoch: 1,
    };
    for i in 0..2 {
        check_desktop()?;
        let a = translated(33, 17, i * 2);
        let b = translated(33, 17, (i + 1) * 2);
        gpu.with_sequential(
            pair(key, (33, 17), (i as u64, &a), (i as u64 + 1, &b), false),
            3,
            p,
            options,
        )?;
    }
    for (w, h) in [(1920, 1080), (2560, 1440)] {
        // Compare four consecutive hits against the same source pairs without
        // reuse. Source generation and truth checks are outside timings.
        let key = StreamKey {
            session: 101,
            epoch: h as u64,
        };
        let frames: Vec<_> = (0..6).map(|i| translated(w, h, i * 2)).collect();
        let mut legacy_ms = [0.0f64; 5];
        let mut sequential_ms = [0.0f64; 5];
        let mut legacy_gpu = [0.0f64; 5];
        let mut sequential_gpu = [0.0f64; 5];
        let mut bytes = 0usize;
        let mut compared = 0usize;
        let mut hits = 0usize;
        for sequential in [false, true] {
            gpu.reset_sequence();
            for i in 0..5 {
                std::thread::sleep(std::time::Duration::from_millis(650));
                check_desktop()?;
                let a = &frames[i];
                let b = &frames[i + 1];
                let start = std::time::Instant::now();
                let (out, gpu_ms) = if sequential {
                    let seq = gpu.with_sequential(
                        pair(key, (w, h), (i as u64, a), (i as u64 + 1, b), false),
                        3,
                        p,
                        options,
                    )?;
                    bytes += seq.upload.uploaded_bytes;
                    compared += seq.upload.compared_bytes;
                    hits += usize::from(seq.upload.status == UploadStatus::ReusedSource);
                    (
                        seq.batch.slots.into_iter().next().unwrap().outcome,
                        seq.batch.gpu_ms,
                    )
                } else {
                    gpu.midpoint(a, b, w, h, 3)?
                };
                let call =
                    (start.elapsed().as_secs_f64() * 1000.0 - gpu.last_limiter_wait_ms()).max(0.0);
                if out != Outcome::Generated(translated(w, h, i * 2 + 1)) {
                    return Err("sequential performance fixture mismatch".into());
                }
                if sequential {
                    sequential_ms[i] = call;
                    sequential_gpu[i] = gpu_ms;
                } else {
                    legacy_ms[i] = call;
                    legacy_gpu[i] = gpu_ms;
                }
            }
        }
        // First call may fill output pages and misses by definition; compare
        // remaining four for steady-state. Median averages the middle two.
        fn median_tail(times: &mut [f64; 5]) -> f64 {
            let tail = &mut times[1..];
            tail.sort_by(f64::total_cmp);
            (tail[1] + tail[2]) / 2.0
        }
        println!("{w}x{h}: legacy {:.4} ms CPU+GPU, {:.4} ms GPU; sequential {:.4} ms CPU+GPU, {:.4} ms GPU; {hits}/5 hits, uploaded {bytes}/{} bytes, compared {compared} bytes; exact RGB",median_tail(&mut legacy_ms),median_tail(&mut legacy_gpu),median_tail(&mut sequential_ms),median_tail(&mut sequential_gpu),frames[0].len()*10);
    }
    Ok(())
}
