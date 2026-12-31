# Frost

*Frame Rate Optimization & Scaling Toolkit* · [Español](README.es.md)

Frost is a Linux desktop experiment in window scaling and frame interpolation. It can draw an overlay on a focused X11 or XWayland window. Try **Demo** first to see a generated pattern in a separate viewer.

## Run from the project root

Use Rust and Cargo, a native linker, Vulkan loader and systemd development libraries, glslc and spirv-val. Desktop tests also link GLib and GStreamer 1.0 (app and video). Use a graphical Linux session for the UI.

```sh
cargo test --workspace --locked
cargo build --manifest-path frost-ui/desktop/Cargo.toml --release --locked
./frost-ui/desktop/target/release/frost-desktop
```

The first command covers the core workspace only. Desktop has its own lockfile. Add `--offline` only with a populated Cargo cache. Record the Rust, shader tool and driver versions when comparing runs.

## Try a window

In **Global**, select **Superponer · X11 / XWayland**, press **Iniciar** and focus a non-sensitive window within five seconds. The whole client area can appear, including browser tabs. Return to Frost and press **Detener** to end capture.

Use an opaque, rectangular client with EWMH, XComposite and XShape 1.1. Native Wayland windows are outside the overlay path. XWayland may miss native surfaces above the client. Interpolation waits for the next frame and adds latency. No GPU or sustained frame rate is certified. NIS is experimental.

## Architecture and contributions

`frost-ui/desktop` coordinates capture and presentation. `frost-render` provides CPU processing and separate Vulkan projects. `frost-frame-stats` tracks cadence and `frost-telemetry` reads system data.

Target `integration/laptop` for changes. Reserve `main` for stable releases. Include reproduction steps, expected and actual output, and sanitized diagnostics. Update both languages together.

No project-wide license is declared. Third-party terms apply to their respective components. See [verification, CI proposal and notices](docs/en/verification.md).

[Contribution guide](CONTRIBUTING.md)
