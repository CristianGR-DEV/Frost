# Verificación y distribución

[Inicio](../../README.es.md) · [English](../en/verification.md) · [Compatibilidad y mediciones](benchmark.md) · [Hoja de ruta](roadmap.md)

## CI en Linux

El [flujo](../../.github/workflows/linux.yml) se activa para envíos y solicitudes de cambio dirigidos a `integration/laptop`. Una sola tarea en Ubuntu 24.04 alojada por GitHub usa Rust 1.101.0 y un único proceso de compilación de Cargo. La acción de descarga está fijada por commit, con lectura del contenido y sin guardar credenciales. No se configuran secretos del proyecto, cachés compartidas ni subida de artefactos.

1. Instala los paquetes del flujo. El enlace de ash requiere el cargador Vulkan. El escritorio usa systemd y sus pruebas enlazan GLib y GStreamer con los componentes core, app y video. Las cabeceras de Wayland y xkbcommon cubren la gestión de ventanas.
2. Descarga las dependencias de la raíz, vulkan-demo, vulkan-scale, vulkan-interop y escritorio con `cargo fetch --locked`. Ejecuta `cargo build --release --frozen` y `cargo test --release --frozen` en cada directorio, añadiendo `--workspace` en la raíz. El modo congelado fija la resolución e impide el acceso de Cargo a la red.
3. Los scripts de compilación invocan glslc y spirv-val. Antes de compilar el escritorio, la CI comprueba con spirv-val las doce salidas de la demo (ocho base y cuatro variantes estáticas que solo se compilan) para Vulkan 1.1 y las cuatro de escalado para Vulkan 1.2. Se validan los módulos sin ejecutarlos en hardware. La CI también ejecuta la [referencia CPU determinista de mosaicos estáticos nativos](../../frost-render/vulkan-demo/tests/static_tile_reference.py); es un modelo, no una ejecución del shader. La variante estática no se selecciona durante la sesión.

En Ubuntu 24.04, instala también `gstreamer1.0-plugins-base` para `videotestsrc`, `videoconvertscale` y `appsink`. El paquete `libgstreamer1.0-0` aporta `identity` y `capsfilter`. La CI comprueba cada elemento con `gst-inspect-1.0` de `gstreamer1.0-tools` antes de compilar. Si falta alguno, revisa los paquetes de ejecución. Las bibliotecas de desarrollo por sí solas no garantizan que esté disponible el vídeo sintético de [la prueba de escritorio](../../frost-ui/desktop/src/stream.rs).

La prueba `stream::tests::converts_and_letterboxes_real_video` sigue activa. La CI ejecuta pruebas predeterminadas y las de escritorio con `gpu-scaling-experimental,async-x2-experimental,shm-capture-experimental` combinadas (incluye salida ampliada); las pruebas gráficas siguen marcadas para omitir. El éxito de la tarea no garantiza FPS ni compatibilidad con dispositivos.

### Verificación de captura compartida en una sesión privada

Compila un ejecutable de pruebas de escritorio con las dos funciones experimentales: `cargo test --release --frozen --features large-output-experimental,shm-capture-experimental --no-run` desde `frost-ui/desktop`. Pasa la ruta absoluta del ejecutable de pruebas de Frost a [`tests/run-virtual-shm.sh`](../../frost-ui/desktop/tests/run-virtual-shm.sh) con `full`. Requiere KWin virtual, XWayland y Mesa por software; crea una sesión aislada y comprueba la ruta exacta de captura, la igualdad RGB a 401×201, cambios recientes, watchdog y limpieza. Nunca ejecutes estas pruebas gráficas omitidas en el escritorio físico. La captura SHM requiere tanto la función de compilación como `FROST_X11_SHM=1`; ante transporte local incompatible o respuesta inválida, vuelve a la captura GetImage reciente. No implementa subida por SHM ni cero copias en GPU. La prueba aislada por software no acredita presentación física ni mejoras de FPS.

La microprueba opcional de captura usa la misma sesión aislada por software. Compila el ejecutable de pruebas combinado y ejecuta [`tests/run-capture-microbench.sh`](../../frost-ui/desktop/tests/run-capture-microbench.sh) con su ruta absoluta. Realiza 8 calentamientos y 32 fotogramas cambiantes verificados por bloque ABBA, 64 muestras por ruta. Consulta [Pruebas de rendimiento](benchmark.md) para los tiempos. No muestra la capa de salida ni inicializa la generación de fotogramas.

### Selección de dispositivo y trabajador de interpolación opcional

La preferencia gráfica es global y se conserva mediante UUID Vulkan de dispositivo y controlador. La detección física se ejecuta por separado; no demuestra la apertura del dispositivo lógico ni trabajo sostenido. Una selección ausente o ambigua no autoriza usar otra GPU. El dispositivo de generación realmente abierto se informa por separado de la preferencia.

El trabajador experimental X2 requiere la función `async-x2-experimental`, `FROST_ASYNC_X2=1`, X2 con Priorizar copias y una selección estable explícita; el piloto se acota a un intermedio y hasta 1280×720 de procesamiento. La ruta óptica avanzada existente también acepta la selección explícita de la interfaz; la variable de experto `FROST_OPTICAL_KEY` solo se utiliza cuando el llamador no transmite una selección explícita. El piloto mide y limita la latencia incluyendo el retardo de anticipación y compara con una referencia de originales con idéntico retardo. Las pruebas CPU no acreditan el rendimiento físico. El trabajador espacial opcional en ventana requiere la función `gpu-scaling-experimental`, selección estable explícita, generación desactivada, ventana X11/XWayland, resolución de proceso reducida y Vecino más cercano, Entero o Bilineal. Se acota por el presupuesto medido de transporte/carga CPU y las capacidades reales del dispositivo, no por un límite fijo de pantalla de 720p. Abre el dispositivo exacto en un trabajador, con un único trabajo pendiente y comprobación de plazos. La alternativa CPU equivalente se identifica; no se selecciona otra GPU silenciosamente. `--listar-gpu` imprime el mismo inventario físico sin interfaz ni dispositivo lógico de cálculo. La detección de propiedades Intel UHD y RTX 3050 Laptop fue correcta; el rendimiento físico del escalado/interpolación aún no se ha verificado. La generación simultánea con escalado GPU sigue pendiente; el modo combinado usa escalado CPU. Las métricas del HUD `GPU AMD DRM` se refieren a una controladora AMD contextual, no a la GPU elegida ni a la presentación del panel; las métricas no disponibles permanecen N/D.

### GPU y sesión gráfica pendientes

Tras revisar el código, ejecuta manualmente la aplicación en una sesión aislada. Prueba Demo, cancela la cuenta atrás y comprueba pérdida de foco, recuperación y parada en una ventana X11 desechable. Registra dispositivo, controlador, ruta activa, resolución, duración y fotogramas capturados, generados y presentados. Separa software y hardware. No ejecutes código de terceros sin revisar en equipos privados.

## Distribución

El [inventario SPDX](../dependencies-spdx.csv) recoge los 269 paquetes externos de los cinco Cargo.lock, incluidos destinos opcionales. Se cotejó cada SHA-256 antes de leer la licencia de Cargo.toml. La columna SPDX normaliza la barra antigua como OR. Revisa los avisos de la selección efectiva antes de distribuir binarios.

El [HUD](../../frost-ui/desktop/src/hud.rs) usa Fira Sans Regular 4.203 integrada en [iced_graphics](https://github.com/iced-rs/iced/blob/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/src/text.rs#L110-L129). No requiere instalar esa fuente. Conserva su [aviso OFL 1.1](../../packaging/FiraSans-OFL.txt). Los metadatos permiten también versiones posteriores. Iced-Icons se integra igualmente y atribuye los glifos a autores de Fontello. Falta confirmar su licencia específica antes de distribuir el ejecutable. El SVG de Frost es independiente.

### Verificación de Iced-Icons antes de distribuir binarios

[iced_graphics 0.14.0](https://github.com/iced-rs/iced/tree/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/fonts) integra Iced-Icons.ttf de forma incondicional en su sistema de fuentes. Desactivar Fira Sans mantiene los iconos integrados. La tabla de nombres indica «Copyright (C) 2020 by original authors @ fontello.com». El paquete carece de licencia separada para los glifos y esa atribución no identifica las colecciones originales. Antes de distribuir binarios, pide al proyecto de origen la correspondencia de glifos y las condiciones de redistribución e incluye los avisos aplicables. Como alternativa, adapta la dependencia para sustituirlos por iconos dibujados de forma independiente con derechos documentados y los mismos puntos de código. Vuelve a compilar, verifica que la fuente original está ausente y prueba cada icono. Conserva por separado el aviso de Fira Sans.

## Shaders

NIS es experimental. Conserva los avisos completos.

* [AMD FidelityFX FSR1](https://github.com/GPUOpen-Effects/FidelityFX-FSR/tree/a21ffb8f6c13233ba336352bdff293894c706575) · [MIT — AMD & Michal Drobot](../../frost-render/vulkan-scale/third_party/fsr1/NOTICE.txt)
* [NVIDIA Image Scaling 1.0.3](https://github.com/NVIDIAGameWorks/NVIDIAImageScaling/tree/35e13ba316c98eeecf16f37eae70ce88019911f6) · [MIT — NVIDIA](../../frost-render/vulkan-scale/third_party/nis/NOTICE.txt)
