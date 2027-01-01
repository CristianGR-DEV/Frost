# Frost

*Frame Rate Optimization & Scaling Toolkit* · [Español](README.es.md)

**PRE-ALPHA — not a stable release.** Frost is a Linux desktop experiment in window scaling and frame interpolation. The experimental overlay targets a selected or focused X11/XWayland client; actual capture, generated output and focus recovery must be verified on each runtime. Try **Demo** first to see a generated pattern in a separate viewer.

## Run from the project root

Use Rust and Cargo, a native linker, systemd development libraries and a Vulkan loader/driver for GPU features, glslc and spirv-val. Desktop tests also link GLib and GStreamer 1.0 (app and video). Use a graphical Linux session for the UI.

```sh
cargo test --workspace --locked
cargo build --manifest-path frost-ui/desktop/Cargo.toml --release --locked
./frost-ui/desktop/target/release/frost-desktop
```

The first command covers the core workspace only. Desktop has its own lockfile. Add `--offline` only with a populated Cargo cache. Record the Rust, shader tool and driver versions when comparing runs.

## Try a window

In **Global**, select **Superponer · X11 / XWayland**, choose a non-sensitive client with **Elegir ventana**, or leave it automatic; press **Iniciar** and focus it within five seconds. The whole client area can appear, including browser tabs. Return to Frost and press **Detener** to end capture.

Use an opaque, rectangular client with EWMH, XComposite and XShape 1.1. Native Wayland windows are outside the overlay path. XWayland may miss native surfaces above the client. Interpolation waits for the next frame and adds latency. No GPU or sustained frame rate is certified. NIS is experimental.

## Known blocker and verification status

The optional asynchronous X2/Maximize Copies path is hard-limited to **1280×720 processing**, one intermediate and a pinned compatible device. A 1920×1080 native request is refused; reducing native processing without a native reconstruction path is also refused to preserve originals. With no safe layer, the game remains native, Frost generates zero frames and its in-game HUD is not displayed. Game and physical-display FPS remain unknown; do not infer gain from a software copy counter. A foreground/focus-resume change and a positive X11 fixture are prepared, but do not claim Alt+Tab recovery or 1080p generation until the real test passes. The standalone ARGB panel raster is inactive, not an actual HUD presenter. The new experimental native pair/warp worker and split capture leases compile independently but have no active desktop caller. They do not remove the 720p admission cap or enable no-counter operation at 1080p. See [verification](docs/en/verification.md).

## Architecture and contributions

`frost-ui/desktop` coordinates capture and presentation. `frost-render` provides CPU processing and separate Vulkan projects. `frost-frame-stats` tracks cadence and `frost-telemetry` reads system data.

Target `integration/laptop` for changes. Reserve `main` for stable releases. Include reproduction steps, expected and actual output, and sanitized diagnostics. Update both languages together.

No project-wide license is declared. Third-party terms apply to their respective components. See [verification, CI proposal and notices](docs/en/verification.md).

[Contribution guide](CONTRIBUTING.md)
