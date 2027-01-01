# Verification and distribution

[Home](../../README.md) · [Español](../es/verification.md) · [Compatibility and measurements](benchmark.md) · [Roadmap](roadmap.md)

## Linux CI

The [workflow](../../.github/workflows/linux.yml) targets pushes and pull requests to `integration/laptop`. A single GitHub-hosted Ubuntu 24.04 job uses Rust 1.101.0 and one Cargo build worker. Checkout is pinned by commit with read-only contents access and no persisted credentials. No project secrets, shared caches or artifact uploads are configured.

1. Install the packages listed in the workflow. The ash backend loads Vulkan dynamically. A Vulkan loader and compatible driver are required for optical processing, not for launching the CPU-only interface. Desktop uses systemd and its tests link GLib and GStreamer core, app and video. Wayland and xkbcommon headers cover the windowing stack.
2. Fetch the root, vulkan-demo, vulkan-scale, vulkan-interop and desktop graphs with `cargo fetch --locked`. Run `cargo build --release --frozen` and `cargo test --release --frozen` in each directory, adding `--workspace` at the root. Frozen mode locks resolution and disables Cargo network access.
3. The build scripts invoke glslc and spirv-val. Before desktop builds, CI checks all twelve demo outputs (eight baseline and four compile-only static tile variants) for Vulkan 1.1 and four scaling outputs for Vulkan 1.2 with spirv-val. Validation checks the modules without running them on hardware. CI also runs the deterministic [native static tile CPU reference](../../frost-render/vulkan-demo/tests/static_tile_reference.py); it is a model, not shader execution. The static variant is not selected by the runtime.

On Ubuntu 24.04, also install `gstreamer1.0-plugins-base` for `videotestsrc`, `videoconvertscale` and `appsink`. The `libgstreamer1.0-0` package supplies `identity` and `capsfilter`. CI checks each element with `gst-inspect-1.0` from `gstreamer1.0-tools` before building. If one is missing, check the runtime packages. Development libraries alone do not guarantee that the [desktop test](../../frost-ui/desktop/src/stream.rs) can generate synthetic video.

The `stream::tests::converts_and_letterboxes_real_video` test remains enabled. CI runs default features plus combined `gpu-scaling-experimental,async-x2-experimental,shm-capture-experimental` desktop tests (including large-output); graphical fixtures remain ignored. A passing job provides no frame-rate or device compatibility guarantee.

### Private shared-memory capture verification

Compile a desktop test executable with both experimental features: `cargo test --release --frozen --features large-output-experimental,shm-capture-experimental --no-run` from `frost-ui/desktop`. Pass the resulting absolute Frost test-executable path to [`tests/run-virtual-shm.sh`](../../frost-ui/desktop/tests/run-virtual-shm.sh) with `full`. This requires local KWin virtual mode, XWayland and Mesa software rendering; it starts a fresh isolated session and checks exact route selection, 401×201 RGB parity, fresh frames, watchdog and cleanup. Never run these ignored tests in the physical desktop session. The SHM transport requires both the compile-time feature and `FROST_X11_SHM=1`; it falls back to fresh GetImage capture on unsupported local transport or invalid replies. No SHM upload or GPU zero-copy is implemented. As with other tests, the isolated software result does not prove display scanout or frame-rate gains.

The optional capture microbenchmark uses the same isolated software session. Build the combined test executable and run [`tests/run-capture-microbench.sh`](../../frost-ui/desktop/tests/run-capture-microbench.sh) with its absolute path. It executes 8 warmups and 32 verified changing frames per ABBA block, 64 samples per route. See [Benchmarks](benchmark.md) for timings. It does not map an output overlay or initialize frame generation.

### Device selection and optional interpolation worker

The GUI preference is global and persisted using the Vulkan device+driver UUID. Physical discovery runs separately; it is not proof of logical-device opening or sustained work. A pin that is absent or ambiguous does not permit falling back to another GPU. The actual joined generation device is reported separately from the preference.

The experimental X2 worker requires the compile feature `async-x2-experimental`, `FROST_ASYNC_X2=1`, X2 with Maximize Copies and an explicit stable pin; the pilot is bounded to one intermediate and at most 1280×720 processing. The existing advanced optical path also accepts the explicit GUI pin; the expert environment variable `FROST_OPTICAL_KEY` is used only when no explicit pin is passed by the caller. The pilot measures and caps latency including lookahead, and comparison is against a matched delayed-original baseline. No physical GPU throughput claim follows from CPU tests. The optional `FROST_CAPTURE_GOVERNOR=1` capture governor remains a bounded experimental pilot; it is not evidence of physical FPS. The optional attached spatial worker requires feature `gpu-scaling-experimental`, an explicit stable pin, frame generation off, an attached X11/XWayland window, reduced processing size and Nearest, Integer or Bilinear. It is bounded by the measured transport/CPU payload budget and actual device capabilities, not a fixed 720p display limit. It opens the exact device on a worker, with a single outstanding job and deadline checks. An equivalent CPU fallback is labelled; no other GPU is silently selected. `--listar-gpu` prints the same physical inventory without a GUI or logical compute device. Physical adapter discovery does not verify physical scale/interpolation throughput; do not infer compatibility from an adapter listing. Simultaneous generation and GPU scaling remains pending; combined mode uses CPU scaling. HUD `GPU AMD DRM` metrics refer to a contextual AMD controller, not the chosen Frost GPU or panel scanout; unavailable metrics remain N/D.

### Pending GPU and display checks

After code review, manually launch the application in an isolated session. Try Demo, cancel the countdown and test focus loss, recovery and stop on a disposable X11 window. Record device, driver, active backend, resolution, duration and separate captured, generated and presented frame counts. Separate hardware from software results. Keep unreviewed third-party code off private runners.

### PRE-ALPHA candidate status

The offline candidate check passed 179 default desktop tests (17 ignored) and 215 all-feature tests (21 ignored), with zero failures. Independent frozen suites passed 114 core, 59 default and 63 all-feature Vulkan demo (7 ignored in the latter), 19 scaling and 18 default/19 all-feature interop. These are compiled test executions, with overlap between configurations, not unique tests or a game benchmark. The end-to-end `virtual_explicit_async_hud_focus_resume` fixture compiled but was ignored: it requires private KWin, an X11 client, a real pinned device and positive proof of HUD pixels, distinct original/generated copies and return to the same window. No such path or physical GPU throughput is certified. A native 1920×1080 request remains refused by the asynchronous pilot's hard 1280×720 limit. When no safe layer is created, the game remains native and Frost's HUD is absent. Do not mask this refusal or invent FPS.

### Inactive native-frame prototype

The `native-pair-experimental` Vulkan crate feature and `native-flow-capture-experimental` / `native-pair-worker-experimental` desktop features compile a native/low-resolution pair lease, one-owner allocator and two-pass native warp. No production caller is connected to this worker: it neither removes the existing asynchronous 720p cap nor enables unmonitored GPU work. A separate bounded private llvmpipe dispatch fixture previously executed on software Vulkan and passed small two-pass output, immutable input and timeout checks. That is actual software dispatch, not physical hardware or a game benchmark. The physical 1920×1080 headless fixture compiled and remains ignored; it requires explicit idle acknowledgement, exact device/driver UUID, measured memory/temperature and deadlines. It does not measure source impact or presentation. No 1080p native generation, GPU compatibility, frame-rate gain, or actual HUD/Alt+Tab is certified. Build and run the physical fixture only in a private idle environment with explicit authorization; do not activate any experimental route or adjust safety budgets to force a pass.

## Distribution

The [SPDX inventory](../dependencies-spdx.csv) covers 301 registry packages across five Cargo.lock files, including optional targets. Each archive was verified against its SHA-256 before reading Cargo.toml. The SPDX column normalizes legacy slashes to OR. Review notices for the actual build before shipping binaries.

The [HUD](../../frost-ui/desktop/src/hud.rs) uses Fira Sans Regular 4.203 embedded by [iced_graphics](https://github.com/iced-rs/iced/blob/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/src/text.rs#L110-L129). No system installation of that font is required. Retain its [OFL 1.1 notice](../../packaging/FiraSans-OFL.txt). Font metadata also allows later versions. The embedded Iced-Icons font credits original authors at Fontello. Confirm its specific glyph licensing before distributing binaries. The Frost SVG is separate.

### Iced-Icons binary release check

[iced_graphics 0.14.0](https://github.com/iced-rs/iced/tree/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/fonts) includes Iced-Icons.ttf unconditionally in its font system. Disabling Fira Sans leaves the icons embedded. The font name table says “Copyright (C) 2020 by original authors @ fontello.com”. The archive contains no separate glyph license and the attribution alone does not identify the original icon sets. Obtain the glyph mapping and redistribution terms from upstream and include applicable notices before releasing binaries. Alternatively patch the dependency to substitute independently drawn icons with documented rights and matching code points. Rebuild, check the original font is absent and test every icon. Keep the Fira Sans notice separately.

## Shaders

NIS is experimental. Retain both notices.

* [AMD FidelityFX FSR1](https://github.com/GPUOpen-Effects/FidelityFX-FSR/tree/a21ffb8f6c13233ba336352bdff293894c706575) · [MIT — AMD & Michal Drobot](../../frost-render/vulkan-scale/third_party/fsr1/NOTICE.txt)
* [NVIDIA Image Scaling 1.0.3](https://github.com/NVIDIAGameWorks/NVIDIAImageScaling/tree/35e13ba316c98eeecf16f37eae70ce88019911f6) · [MIT — NVIDIA](../../frost-render/vulkan-scale/third_party/nis/NOTICE.txt)
