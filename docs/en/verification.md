# Verification and distribution

[Home](../../README.md) · [Español](../es/verification.md) · [Compatibility and measurements](benchmark.md) · [Roadmap](roadmap.md)

## Linux CI

The [workflow](../../.github/workflows/linux.yml) targets pushes and pull requests to `integration/laptop`. A single GitHub-hosted Ubuntu 24.04 job uses Rust 1.101.0 and one Cargo build worker. Checkout is pinned by commit with read-only contents access and no persisted credentials. No project secrets, shared caches or artifact uploads are configured.

1. Install the packages listed in the workflow. The linked ash backend needs the Vulkan loader. Desktop uses systemd and its tests link GLib and GStreamer core, app and video. Wayland and xkbcommon headers cover the windowing stack.
2. Fetch the root, vulkan-demo, vulkan-scale, vulkan-interop and desktop graphs with `cargo fetch --locked`. Run `cargo build --release --frozen` and `cargo test --release --frozen` in each directory, adding `--workspace` at the root. Frozen mode locks resolution and disables Cargo network access.
3. The build scripts invoke glslc and spirv-val. Before desktop builds, CI checks all twelve demo outputs (eight baseline and four compile-only static tile variants) for Vulkan 1.1 and four scaling outputs for Vulkan 1.2 with spirv-val. Validation checks the modules without running them on hardware. CI also runs the deterministic [native static tile CPU reference](../../frost-render/vulkan-demo/tests/static_tile_reference.py); it is a model, not shader execution. The static variant is not selected by the runtime.

On Ubuntu 24.04, also install `gstreamer1.0-plugins-base` for `videotestsrc`, `videoconvertscale` and `appsink`. The `libgstreamer1.0-0` package supplies `identity` and `capsfilter`. CI checks each element with `gst-inspect-1.0` from `gstreamer1.0-tools` before building. If one is missing, check the runtime packages. Development libraries alone do not guarantee that the [desktop test](../../frost-ui/desktop/src/stream.rs) can generate synthetic video.

The `stream::tests::converts_and_letterboxes_real_video` test remains enabled. Only default features and non-ignored tests run. A passing job provides no frame-rate or device compatibility guarantee.

### Pending GPU and display checks

After code review, manually launch the application in an isolated session. Try Demo, cancel the countdown and test focus loss, recovery and stop on a disposable X11 window. Record device, driver, active backend, resolution, duration and separate captured, generated and presented frame counts. Separate hardware from software results. Keep unreviewed third-party code off private runners.

## Distribution

The [SPDX inventory](../dependencies-spdx.csv) covers 269 registry packages across five Cargo.lock files, including optional targets. Each archive was verified against its SHA-256 before reading Cargo.toml. The SPDX column normalizes legacy slashes to OR. Review notices for the actual build before shipping binaries.

The [HUD](../../frost-ui/desktop/src/hud.rs) uses Fira Sans Regular 4.203 embedded by [iced_graphics](https://github.com/iced-rs/iced/blob/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/src/text.rs#L110-L129). No system installation of that font is required. Retain its [OFL 1.1 notice](../../packaging/FiraSans-OFL.txt). Font metadata also allows later versions. The embedded Iced-Icons font credits original authors at Fontello. Confirm its specific glyph licensing before distributing binaries. The Frost SVG is separate.

### Iced-Icons binary release check

[iced_graphics 0.14.0](https://github.com/iced-rs/iced/tree/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/fonts) includes Iced-Icons.ttf unconditionally in its font system. Disabling Fira Sans leaves the icons embedded. The font name table says “Copyright (C) 2020 by original authors @ fontello.com”. The archive contains no separate glyph license and the attribution alone does not identify the original icon sets. Obtain the glyph mapping and redistribution terms from upstream and include applicable notices before releasing binaries. Alternatively patch the dependency to substitute independently drawn icons with documented rights and matching code points. Rebuild, check the original font is absent and test every icon. Keep the Fira Sans notice separately.

## Shaders

NIS is experimental. Retain both notices.

* [AMD FidelityFX FSR1](https://github.com/GPUOpen-Effects/FidelityFX-FSR/tree/a21ffb8f6c13233ba336352bdff293894c706575) · [MIT — AMD & Michal Drobot](../../frost-render/vulkan-scale/third_party/fsr1/NOTICE.txt)
* [NVIDIA Image Scaling 1.0.3](https://github.com/NVIDIAGameWorks/NVIDIAImageScaling/tree/35e13ba316c98eeecf16f37eae70ce88019911f6) · [MIT — NVIDIA](../../frost-render/vulkan-scale/third_party/nis/NOTICE.txt)
