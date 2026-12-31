# Verification and distribution

[Home](../../README.md) · [Español](../es/verification.md)

## Proposed CI

On each pull request targeting `integration/laptop`, run two independent Linux jobs. Record Rust, Cargo, glslc and spirv-val versions.

### CPU

Run the root workspace tests.

```sh
cargo test --workspace --locked
```

### Shaders and desktop

Install the libraries listed in the README. Build scripts invoke glslc and spirv-val. Desktop checks alone miss vulkan-scale.

```sh
for dir in frost-render/vulkan-demo frost-render/vulkan-scale frost-render/vulkan-interop frost-ui/desktop
do
  cargo check --locked --all-targets --manifest-path "$dir/Cargo.toml" || exit 1
done
```

### Pending GPU and display checks

After code review, manually launch the application in an isolated session. Try Demo, cancel the countdown and test focus loss, recovery and stop on a disposable X11 window. Record device, driver, active backend, resolution, duration and separate captured, generated and presented frame counts. Separate hardware from software results. Keep unreviewed third-party code off private runners.

## Distribution

The [SPDX inventory](../dependencies-spdx.csv) covers 269 registry packages across five Cargo.lock files, including optional targets. Each archive was verified against its SHA-256 before reading Cargo.toml. The SPDX column normalizes legacy slashes to OR. Review notices for the actual build before shipping binaries.

The [HUD](../../frost-ui/desktop/src/hud.rs) uses Fira Sans Regular 4.203 embedded by [iced_graphics](https://github.com/iced-rs/iced/blob/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/src/text.rs#L110-L129). No system installation of that font is required. Retain its [OFL 1.1 notice](../../packaging/FiraSans-OFL.txt). Font metadata also allows later versions. The embedded Iced-Icons font credits original authors at Fontello. Confirm its specific glyph licensing before distributing binaries. The Frost SVG is separate.

## Shaders

NIS is experimental. Retain both notices.

* [AMD FidelityFX FSR1](https://github.com/GPUOpen-Effects/FidelityFX-FSR/tree/a21ffb8f6c13233ba336352bdff293894c706575) · [MIT — AMD & Michal Drobot](../../frost-render/vulkan-scale/third_party/fsr1/NOTICE.txt)
* [NVIDIA Image Scaling 1.0.3](https://github.com/NVIDIAGameWorks/NVIDIAImageScaling/tree/35e13ba316c98eeecf16f37eae70ce88019911f6) · [MIT — NVIDIA](../../frost-render/vulkan-scale/third_party/nis/NOTICE.txt)
