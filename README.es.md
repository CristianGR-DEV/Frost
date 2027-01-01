# Frost

*Frame Rate Optimization & Scaling Toolkit* · [English](README.md)

**PRE-ALFA — no es una versión estable.** Frost es un proyecto experimental de escritorio para Linux que escala imágenes e interpola fotogramas. La capa experimental se dirige al cliente X11/XWayland elegido o enfocado; la captura, la generación efectiva y la recuperación del foco deben verificarse en cada entorno. Prueba primero **Demo** para ver un patrón generado en un visor independiente.

## Ejecutar desde la raíz del proyecto

Necesitas Rust y Cargo, un enlazador nativo, bibliotecas de desarrollo de systemd y cargador/controlador Vulkan para las funciones GPU, glslc y spirv-val. Las pruebas de escritorio también enlazan GLib y GStreamer 1.0 (app y video). Abre la interfaz en una sesión gráfica de Linux.

```sh
cargo test --workspace --locked
cargo build --manifest-path frost-ui/desktop/Cargo.toml --release --locked
./frost-ui/desktop/target/release/frost-desktop
```

El primer comando solo prueba el espacio de trabajo principal. El escritorio tiene su propio Cargo.lock. Añade `--offline` si la caché de Cargo ya contiene las dependencias. Para comparar ejecuciones, anota las versiones de Rust, las herramientas de shaders y el controlador.

## Probar una ventana

En **Global**, selecciona **Superponer · X11 / XWayland**, elige un cliente sin datos sensibles con **Elegir ventana** o deja el modo automático; pulsa **Iniciar** y enfócalo en cinco segundos. Puede verse toda el área del cliente, incluidas las pestañas del navegador. Vuelve a Frost y pulsa **Detener** para terminar la captura.

Usa una ventana opaca y rectangular con EWMH, XComposite y XShape 1.1. La capa no admite ventanas Wayland nativas. XWayland puede omitir superficies nativas superpuestas. La interpolación espera al siguiente fotograma y añade latencia. No se certifica ninguna GPU ni tasa sostenida de fotogramas. NIS es experimental.

## Bloqueo conocido y estado de verificación

La ruta opcional X2 asíncrona/Priorizar salida tiene un límite estricto de **1280×720 de procesamiento**, un intermedio y una GPU compatible seleccionada. Rechaza una solicitud nativa de 1920×1080; también rechaza reducir la resolución nativa sin reconstrucción a tamaño nativo, para conservar los originales. Cuando no puede crear una capa segura, el juego sigue visible de forma nativa, Frost genera cero fotogramas y su HUD en partida no aparece. No se conocen los FPS del juego ni los del monitor; un contador de copias no demuestra una mejora. Hay un cambio de recuperación de foco y una prueba positiva X11 preparados, pero no se certifica Alt+Tab ni generación a 1080p hasta superar las pruebas reales. El raster ARGB independiente permanece inactivo, no es un HUD operativo. El nuevo trabajador experimental de pares nativos/warp y la captura con dos reservas compilan por separado, pero no tienen un llamador activo en el escritorio. No eliminan el límite de admisión de 720p ni activan la ruta sin contador a 1080p. Consulta [verificación](docs/es/verification.md).

## Arquitectura y contribuciones

`frost-ui/desktop` coordina captura y presentación. `frost-render` incluye procesamiento por CPU y proyectos Vulkan independientes. `frost-frame-stats` mide la cadencia y `frost-telemetry` recoge datos del sistema.

Dirige los cambios a `integration/laptop`. Reserva `main` para versiones estables. Incluye pasos para reproducir el problema, resultado esperado y real y diagnósticos sin datos privados. Actualiza ambos idiomas a la vez.

No se declara una licencia general del proyecto. Cada componente externo conserva sus propias condiciones. Consulta la [verificación, propuesta de CI y avisos](docs/es/verification.md).

[Guía de contribución](CONTRIBUTING.es.md)
