# Frost roadmap

[Español](../es/roadmap.md) · [README](../../README.md) · [Benchmarks](benchmark.md) · [Verification](verification.md)

Frost is a pre-alpha Rust application for Linux that aims to make scaling and frame interpolation practical on both dedicated GPUs and resource-constrained systems, including older integrated graphics. Scaling and frame generation should work independently or together. The roadmap prioritizes measured improvements over adding complexity.

## Current evidence

The development candidate passes 308 default tests, including 112 desktop tests; the experimental desktop configuration passes 119 tests. Shader validation and isolated software tests are useful but do not establish end-to-end hardware performance. A CPU SSE2 vertical scaling microbenchmark measured 2.65× at a row width of 1280 and 2.79× at 1920 versus its scalar equivalent. These are kernel speedups, not application FPS. Native Wayland presentation, sustained hardware frame generation and performance on older integrated graphics remain unverified. See [Verification](verification.md) for revision-specific results and CI status.

The test-only asynchronous transport reserves at most one pair, rejects stale results, and leaves original-frame scheduling independent in the simulated worker tests. It is not yet attached to the live Vulkan renderer. An experimental native shader shortcut for tiles with exactly equal RGB throughout their current tile and halo is compiled but not selected at runtime. The CPU reference covers 435,078 synthesized RGB/tag checks, not GPU equivalence or measured performance.

The deadline policy now has a tested, dormant path that represents unavailable GPU utilization explicitly. It does not activate interpolation on devices without a verified utilization counter. The asynchronous worker and hardware admission still require validation.

The development candidate also passes 123 desktop tests with both experimental features. The synchronous cadence path now plans sources and validates results separately; the live asynchronous worker is still not wired. A separately callable bounded-deferred memory API does not require the optional memory-budget extension, but is not selected by default. Local MIT-SHM capture is opt-in. The private software XWayland fixture validated both acquisition routes at 401×201 with exact pixel parity, fresh changes, watchdog recovery and clean shutdown. This is functional verification, not a physical GPU benchmark or zero-copy claim.

## P0 — Reliable presentation and measurement

- Complete same-window capture and presentation tests on supported X11/XWayland environments; handle focus, resizing, fullscreen, cancellation and device loss. Hide stale overlays automatically and restore the underlying application.
- Establish repeatable end-to-end A/B measurements with identical input, including video scaling, frame generation and both together. Separate captured frames, originals and generated frames actually presented, discarded frames, latency and resource usage. Do not equate copied frames with displayed frames.
- Validate device selection and sustained workloads on AMD, NVIDIA and Intel graphics. Report unsupported or untested configurations explicitly. Improve native Wayland capture and presentation separately, preserving portal consent and target identity.

- Native Wayland portal capture does not provide permission to replace another client's surface. Investigate compositor-specific integration in isolated sessions; otherwise report unsupported presentation rather than open an unrelated viewer or capture the monitor. See [Wayland protocol](https://wayland.freedesktop.org/docs/book/Protocol.html) and [ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html).

## P1 — Low-resource engine

- Reuse GPU buffers safely, bound in-flight work, adapt to memory pressure and record measured peak RAM/VRAM. Treat driver memory budgets as estimates.
- Implement interoperable GPU-resident transport when external memory, format and synchronization capabilities are supported. Keep an explicit copy-based fallback; measure transport rather than assume zero-copy.
- Integrate portable CPU fallbacks and runtime-selected SIMD kernels. Avoid mandatory modern GPU features. Preserve scaling-only access even if interpolation is unavailable.
- Tune interpolation resolution relative to the selected display, bounded by detected hardware capability rather than a fixed 1440p ceiling. Allocate GPU time adaptively only when output cadence, net presented FPS and latency justify the cost. Degrade gracefully when they do not.

## P2 — Quality and usability

- Detect static tiles and HUD regions conservatively, cache only useful history and invalidate on scene changes. Enable this optimization only after measuring net resource savings and preservation of fine detail and motion.
- Refine interpolation for difficult motion, occlusions and scene cuts. Validate 2×, 3× and 4× modes separately; do not assume higher multipliers are always beneficial.
- Keep display-relative presets, accessible controls and lightweight performance overlays, including smooth histories and honest original/generated/output counters. Show unavailable metrics as unavailable.

## P3 — Optional research

Evaluate a small neural optical-flow or confidence refiner as an optional companion to classical interpolation. Train separately using synthetic ground truth and authorized high-frame-rate recordings, holding out scenes and games for evaluation. Promote it only if visual quality and end-to-end cost justify it, particularly on integrated graphics. No neural model is required for baseline operation.

## Release conditions

Merge development changes into the main branch only after reproducible tests, relevant feature and hardware checks, regression and sustained-run tests, and a documented compatibility matrix. Release packaging also requires bilingual build and troubleshooting guides, license and third-party notice review, and reliable installation/uninstallation. Publish measured capabilities, clear limitations and benchmark conditions; no hardware support or real-time performance is implied by passing CI alone.
