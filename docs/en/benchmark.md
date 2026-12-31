# Compatibility and measurement protocol

[Español](../es/benchmark.md) · [Build and CI](verification.md) · [Run Frost](../../README.md)

## Evidence

**Hardware inventory only.** ASUS TUF Gaming F15, Core i5-11400H, Linux 7.3.8-1-cachyos. PCI and kernel inspection found Intel UHD Graphics (i915) and RTX 3050 Mobile (NVIDIA module 620.85.02). This snapshot does not identify a selected Vulkan device, user-space driver or API version for a run. No physical frame rate, latency, A/V or memory result is available.

**Functional baseline.** TUF-F15 release logs, Linux x86_64, Rust and Cargo 1.101.0, default features. ✓ passed, — ignored. These counts cover five test suites, including intentional manual fixtures. Twelve shader modules passed static validation.

|  | ✓ | — |
|---|---:|---:|
| Workspace | 111 | 1 |
| vulkan-demo | 41 | 5 |
| vulkan-interop | 18 | 0 |
| vulkan-scale | 13 | 7 |
| Desktop | 87 | 15 |
| **Total** | **270** | **28** |

**Opt-in device load monitor.** `FROST_NVML=1` enables the optional local NVIDIA NVML reader. Run `frost-vulkan-demo --list-adapters` with that variable, and copy the exact printed `FROST_OPTICAL_KEY` (device and driver UUID) for the chosen adapter before starting Frost. The initial NVIDIA RTX 3050 preflight was verified by matching PCI and device UUID. It is not a frame-generation performance test. Intel UHD lacks the required readable device-load counter in the tested configuration; keep generation off and preserve originals and scaling. The cached NVIDIA reading is whole-device utilization, not Frost-only or a measure of presented FPS. Missing or stale samples are not interpreted as zero. A private 720p source-only output check with Intel passed; physical presentation remains unmeasured.

**CPU scaling microbenchmark.** On the tested Core i5-11400H, 31 alternating batches of 128 identical synthetic rows compared scalar and runtime SSE2 vertical blending. At width 1280, median 5.880 µs/row vs 2.222 µs/row (2.65×); p95 6.337 vs 2.354 µs. At width 1920, median 8.582 vs 3.081 µs/row (2.79×); p95 9.192 vs 3.429 µs. Output matched byte for byte, including odd widths and padding. Scalar fallback is retained. This is a microkernel measurement, not end-to-end scaling or FPS. The integrated desktop build passed 96 default tests and 103 with experimental output enabled; no new physical display measurements.

## Test matrix

Every physical measurement below is pending. Record eligibility, functional outcome and performance separately. A rejected configuration has no throughput result.

| Route | Evidence and next check |
|---|---|
| X11 | Test an opaque client with EWMH, XComposite and XShape 1.1. Verify selection, focus loss, overlap, recovery and stop. |
| XWayland | Repeat separately under a named Wayland compositor. Native surfaces above the client can escape detection. Check with an obscuring test window. |
| Native Wayland | Outside the attached overlay path. Verify safe refusal without capturing another client. Running the UI alone proves no capture capability. |
| CPU | Use bilinear as a control. Test Lanczos3 and exact 2× Scale2x separately. Record any fallback and the actual filter. No equivalent CPU FSR1 or guaranteed automatic optical fallback is assumed. |
| Optical Vulkan | [Adapter checks](../../frost-render/vulkan-demo/src/adapters.rs) require Vulkan ≥1.2 and compute limits, rejecting software CPU devices. Eight modules target Vulkan 1.1. Test each physical adapter separately. |
| FSR1 / NIS | [Standalone scaling](../../frost-render/vulkan-scale/src/capabilities.rs) targets Vulkan 1.2, compute, 8-bit buffer storage and sufficient memory. Four modules include two FSR1 variants and experimental NIS. Run isolated fixtures only on eligible idle hardware. These are not desktop menu selections. Record exact driver, variant, sharpness and device API. |

[Output bounds](../../frost-ui/desktop/src/scale.rs) apply to the client destination. Record actual client, internal processing and output dimensions independently. A scaled window on a larger panel does not validate native output.

| Destination | Demo | Attached X11 / XWayland |
|---|---|---|
| 1280×720 | Within bounds | Test native and 640×360 input |
| 1920×1080 | Upper bound | Test native and 1280×720 input |
| 2560×1440 | Outside | Default upper bound. Test 1280×720 input |
| 3840×2160 | Outside | Default rejects. Experimental candidate with 1920×1080 input |
| 7680×4320 | Outside | Default rejects. Experimental candidate with 3840×2160 input |

For the last two rows isolate a build with `large-output-experimental`. Verify monitor geometry, transport and memory before proceeding. Stop on rejection or pressure. Start with generation off. Check optical capacity independently. Planning tests alone cannot establish display support.

## Software tests

No laptop settings were changed. Record the existing refresh rate and VRR. Control them only in an authorized test session. Record commit, features, source hash, compositor version, driver, active adapter and power mode. Keep the display, audio route and thermal conditions constant. Physical instrumentation is optional.

| Protocol | Source | Warm-up | Measurement | Repetitions per configuration |
|---|---|---:|---:|---:|
| `quick` | Original 55 s synthetic clip | 5 s | 30 s | 1 |
| `long` | Continuous source with at least 150 usable seconds per pass | 30 s | 120 s | 3 |

1. Start timing once capture is stable. The quick clip allows 20 s for selection and startup. Restart if fewer than 35 s remain. For the long series allow extra startup time and reset the source before each pass. Avoid cuts or loops during measurement. Keep the two series separate.
2. Compare the source alone, overlay without generation, then one filter or generation mode at a time. Rotate order in the long series. Restart on focus loss, thermal throttling or unplanned backend changes and retain invalid runs with reasons.
3. Record capture, generated frames and X11 copies independently. Divide each count by measured seconds excluding warm-up. Compute cadence per stage when timestamps exist. Identify the interval series in `interval_stage`. X11 copies do not establish visible FPS. Leave physical metrics null without sensors.

## Optional physical measurements

1. For marker and A/V checks use a synthetic source with a moving edge, fixed HUD, monotonic frame ID with parity and a simultaneous white patch and short click once per second. If the test clip lacks those signals, use a dedicated source covering the protocol duration. Record its hash. One possible reference in an authorized session is 30 frames/s on a 60 Hz panel with VRR off.
2. Use a calibrated external camera at ≥4× refresh or equivalent synchronized sensors to observe actual display transitions. Count panel refreshes once, excluding duplicate camera samples. Match IDs and motion against the source. Distinguish original, intermediate, repeat, missing and ambiguous frames. Never infer an intermediate from an unreadable ID alone. Record marker corruption and HUD ghosting.
3. Measure latency from a source trigger visible on a synchronized reference LED to first matching panel light at a fixed scanline. Use a common acquisition clock and subtract calibrated sensor delays. Pair only original IDs. For A/V use the same clock to measure audio onset minus the matching flash, positive for late audio. Report start/end drift and compare with the source-only run. Without synchronized instrumentation leave physical metrics null.

## Results summary

With physical instrumentation, count unique visible frames per measured second. Compute cadence from consecutive unique display transitions, retaining long stalls. For interval, latency and signed A/V, sort valid milliseconds per run and take the 1-based rank `ceil(p × n)` for p = 0.50, 0.95, 0.99. Report n, exclusions and timing uncertainty. Compare medians and ranges across repetitions. Sample process RSS and attributable VRAM once per second, recording peaks in MiB and counter scope. Keep shared memory separate and leave unavailable per-process VRAM null.

## Capture-only microbenchmark — development, 31 December 2026

Private software KWin/XWayland, Intel Core i5-11400H, CachyOS kernel 7.3.8, KWin 6.8.4, Mesa 26.3.1, XWayland 24.1.15; llvmpipe/lavapipe selected. Deterministic 1280×720 changing source; draw and RGB verification outside the timing; 8 warmups and 32 timed captures in each fresh process, ABBA order. No mapped output or interpolation. Actual MIT-SHM selected in both experimental blocks, no fallback. [Reproduce](../../frost-ui/desktop/tests/run-capture-microbench.sh) using the combined desktop test executable as described in [Verification](verification.md).

| Stage (64 samples per route) | GetImage median / p95 | MIT-SHM median / p95 |
|---|---:|---:|
| Complete read_changed wall | 3.608 / 4.475 ms | 2.121 / 2.525 ms |
| Capture | 3.581 / 4.452 ms | 2.105 / 2.509 ms |
| Readback | 1.966 / 2.413 ms | 0.574 / 0.725 ms |
| RGB conversion | 1.396 / 1.679 ms | 1.408 / 1.588 ms |
| Test-process high-water RSS (two blocks) | 27,348 / 27,352 KiB | 23,664 / 23,784 KiB |

Paired wall-median ratios GetImage / MIT-SHM were 1.671× and 1.746×. This indicates a capture-path gain on this software session; it does not measure game FPS, compositor/server memory, PSS, physical scanout, or GPU frame generation. Keep the route opt-in until repeated with relevant real workloads.

## Exchange format

One JSON object per repetition and optional raw CSV events. The template contains no measurements. Use null for unavailable fields and empty CSV cells. Use an opaque run ID, pixel strings such as `1280x720`, and status `pending`, `rejected`, `invalid` or `measured`. Use relative nanoseconds per clock and stage `source`, `capture`, `generated`, `copy`, `display`, `audio` or `memory`. Never subtract timestamps across unsynchronized clocks. Share only sanitized fields, without paths, hostnames, serials, window titles or raw desktop recordings.

```json
{
  "schema": 1,
  "run": null,
  "commit": null,
  "build_features": null,
  "kernel": null,
  "cpu": null,
  "gpu": null,
  "driver": null,
  "vulkan_api": null,
  "session": null,
  "compositor": null,
  "refresh_hz": null,
  "vrr": null,
  "power": null,
  "fixture_sha256": null,
  "source_hz": null,
  "client_px": null,
  "processing_px": null,
  "output_px": null,
  "requested": null,
  "effective": null,
  "fallback_reason": null,
  "status": "pending",
  "warmup_s": null,
  "duration_s": null,
  "protocol": null,
  "repeat": null,
  "captured": null,
  "generated": null,
  "x11_copies": null,
  "physical_unique": null,
  "dropped_ids": null,
  "repeated_ids": null,
  "ambiguous": null,
  "clock": null,
  "instrument_hz": null,
  "uncertainty_ms": null,
  "rss_peak_mib": null,
  "vram_peak_mib": null,
  "memory_scope": null,
  "interval_stage": null,
  "interval_n": null,
  "interval_p50_ms": null,
  "interval_p95_ms": null,
  "interval_p99_ms": null,
  "latency_n": null,
  "latency_p50_ms": null,
  "latency_p95_ms": null,
  "latency_p99_ms": null,
  "av_n": null,
  "av_p50_ms": null,
  "av_p95_ms": null,
  "av_p99_ms": null
}
```

```csv
run,stage,frame_id,kind,t_ns,clock,valid,rss_mib,vram_mib
```
