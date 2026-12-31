# Frost

*Frame Rate Optimization & Scaling Toolkit* · [English](README.md)

Frost es un proyecto experimental de escritorio para Linux que escala imágenes e interpola fotogramas. Puede mostrar una capa sobre una ventana X11 o XWayland activa. Prueba primero **Demo** para ver un patrón generado en un visor independiente.

## Ejecutar desde la raíz del proyecto

Necesitas Rust y Cargo, un enlazador nativo, bibliotecas de desarrollo del cargador Vulkan y de systemd, glslc y spirv-val. Las pruebas de escritorio también enlazan GLib y GStreamer 1.0 (app y video). Abre la interfaz en una sesión gráfica de Linux.

```sh
cargo test --workspace --locked
cargo build --manifest-path frost-ui/desktop/Cargo.toml --release --locked
./frost-ui/desktop/target/release/frost-desktop
```

El primer comando solo prueba el espacio de trabajo principal. El escritorio tiene su propio Cargo.lock. Añade `--offline` si la caché de Cargo ya contiene las dependencias. Para comparar ejecuciones, anota las versiones de Rust, las herramientas de shaders y el controlador.

## Probar una ventana

En **Global**, selecciona **Superponer · X11 / XWayland**, pulsa **Iniciar** y activa una ventana sin datos sensibles en cinco segundos. Puede verse toda el área del cliente, incluidas las pestañas del navegador. Vuelve a Frost y pulsa **Detener** para terminar la captura.

Usa una ventana opaca y rectangular con EWMH, XComposite y XShape 1.1. La capa no admite ventanas Wayland nativas. XWayland puede omitir superficies nativas superpuestas. La interpolación espera al siguiente fotograma y añade latencia. No se certifica ninguna GPU ni tasa sostenida de fotogramas. NIS es experimental.

## Arquitectura y contribuciones

`frost-ui/desktop` coordina captura y presentación. `frost-render` incluye procesamiento por CPU y proyectos Vulkan independientes. `frost-frame-stats` mide la cadencia y `frost-telemetry` recoge datos del sistema.

Dirige los cambios a `integration/laptop`. Reserva `main` para versiones estables. Incluye pasos para reproducir el problema, resultado esperado y real y diagnósticos sin datos privados. Actualiza ambos idiomas a la vez.

No se declara una licencia general del proyecto. Cada componente externo conserva sus propias condiciones. Consulta la [verificación, propuesta de CI y avisos](docs/es/verification.md).

[Guía de contribución](CONTRIBUTING.es.md)
