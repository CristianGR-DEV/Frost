# Compatibilidad y protocolo de medición

[English](../en/benchmark.md) · [Compilación y CI](verification.md) · [Ejecutar Frost](../../README.es.md)

## Evidencia

**Inventario de hardware.** ASUS TUF Gaming F15, Core i5-11400H, Linux 7.3.8-1-cachyos. La inspección de PCI y del kernel detectó Intel UHD Graphics (i915) y RTX 3050 Mobile (módulo NVIDIA 620.85.02). El inventario no identifica qué dispositivo Vulkan, controlador de usuario ni versión de API se usaron en una ejecución. No hay mediciones físicas de FPS, latencia, A/V ni memoria.

**Referencia funcional.** Registros de compilación release del TUF-F15, Linux x86_64, Rust y Cargo 1.101.0, funciones predeterminadas. ✓ superadas, — omitidas. Los recuentos abarcan cinco grupos e incluyen casos manuales. Doce módulos de shader pasaron la validación estática.

|  | ✓ | — |
|---|---:|---:|
| Workspace | 111 | 1 |
| vulkan-demo | 41 | 5 |
| vulkan-interop | 18 | 0 |
| vulkan-scale | 13 | 7 |
| Desktop | 87 | 15 |
| **Total** | **270** | **28** |

**Monitor de carga opcional.** `FROST_NVML=1` habilita el lector local NVML de NVIDIA. Ejecuta `frost-vulkan-demo --list-adapters` con esa variable y copia exactamente el `FROST_OPTICAL_KEY` (UUID del dispositivo y del controlador) que muestre el adaptador elegido antes de iniciar Frost. La comprobación inicial de la RTX 3050 verificó PCI y UUID del dispositivo; no es una prueba de rendimiento generando fotogramas. Intel UHD carece del contador legible exigido en la configuración probada; mantén la generación apagada y conserva originales y escalado. El dato de NVIDIA en caché es ocupación del dispositivo completo, no solo Frost ni FPS visibles. La ausencia o caducidad de la lectura no se interpreta como cero. Pasó una comprobación privada de salida 720p sin generación con Intel; no hay medición física de pantalla.

**Microbenchmark de escalado CPU.** En el Core i5-11400H probado se compararon 31 lotes alternados de 128 filas sintéticas idénticas entre mezcla vertical escalar y SSE2 detectado en ejecución. Anchura 1280: mediana 5,880 µs/fila frente a 2,222 (2,65×); p95 6,337 frente a 2,354 µs. Anchura 1920: mediana 8,582 frente a 3,081 µs/fila (2,79×); p95 9,192 frente a 3,429 µs. La salida coincide byte a byte, incluidas anchuras impares y relleno. Se conserva la alternativa escalar. Es una medición del microkernel, no del escalado completo ni de FPS. La integración de escritorio pasó 96 pruebas predeterminadas y 103 con salida experimental; no hay mediciones físicas nuevas.

## Matriz de pruebas

Todas las mediciones físicas siguientes están pendientes. Separa requisitos, resultado funcional y rendimiento. Una configuración rechazada carece de medición de rendimiento.

| Ruta | Evidencia y siguiente comprobación |
|---|---|
| X11 | Prueba un cliente opaco con EWMH, XComposite y XShape 1.1. Verifica selección, pérdida de foco, solapamiento, recuperación y parada. |
| XWayland | Repite por separado e identifica el compositor Wayland. Las superficies nativas por encima pueden pasar inadvertidas. Compruébalo con una ventana de prueba que tape el cliente. |
| Wayland nativo | Fuera de la ruta de superposición. Comprueba el rechazo seguro sin capturar otro cliente. Abrir la interfaz por sí solo no demuestra capacidad de captura. |
| CPU | Usa bilineal como control. Prueba Lanczos3 y Scale2x exacto a 2× por separado. Registra cada sustitución y el filtro efectivo. No se presupone un equivalente CPU de FSR1 ni sustitución óptica automática. |
| Vulkan óptico | La [selección de adaptador](../../frost-render/vulkan-demo/src/adapters.rs) exige Vulkan ≥1.2 y límites de cómputo, y rechaza dispositivos CPU por software. Ocho módulos tienen como destino Vulkan 1.1. Prueba cada adaptador físico por separado. |
| FSR1 / NIS | El [escalado independiente](../../frost-render/vulkan-scale/src/capabilities.rs) requiere Vulkan 1.2, cómputo, almacenamiento de 8 bits en búferes y memoria suficiente. Cuatro módulos incluyen dos variantes de FSR1 y NIS experimental. Ejecuta casos aislados solo en hardware apto y libre. No son opciones del menú de escritorio. Registra controlador exacto, variante, nitidez y API del dispositivo. |

Los [límites de salida](../../frost-ui/desktop/src/scale.rs) afectan al destino del cliente. Registra por separado las dimensiones reales del cliente, procesamiento interno y salida. Una ventana escalada en un panel mayor no acredita salida nativa.

| Destino | Demo | Superposición X11 / XWayland |
|---|---|---|
| 1280×720 | Dentro del límite | Prueba entrada nativa y 640×360 |
| 1920×1080 | Límite superior | Prueba entrada nativa y 1280×720 |
| 2560×1440 | Fuera | Límite predeterminado. Prueba entrada 1280×720 |
| 3840×2160 | Fuera | Rechazo predeterminado. Candidato experimental con entrada 1920×1080 |
| 7680×4320 | Fuera | Rechazo predeterminado. Candidato experimental con entrada 3840×2160 |

Para las dos últimas filas, aísla una compilación con `large-output-experimental`. Comprueba geometría del monitor, transporte y memoria antes de continuar. Detén la prueba si hay rechazo o presión de memoria. Empieza sin generación. Verifica la capacidad óptica por separado. Las pruebas de planificación por sí solas no acreditan compatibilidad de pantalla.

## Pruebas de software

No se modificaron ajustes del portátil. Anota el refresco y el VRR actuales. Solo se pueden controlar en una sesión de pruebas autorizada. Registra commit, funciones, hash del contenido, versión del compositor, controlador, adaptador activo y alimentación. Mantén constantes la pantalla, la ruta de audio y las condiciones térmicas. La instrumentación física es opcional.

| Protocolo | Fuente | Calentamiento | Medición | Repeticiones por configuración |
|---|---|---:|---:|---:|
| `quick` | Vídeo sintético propio de 55 s | 5 s | 30 s | 1 |
| `long` | Fuente continua de al menos 150 s útiles por pasada | 30 s | 120 s | 3 |

1. Inicia el cronómetro cuando la captura sea estable. En la prueba rápida quedan 20 s de margen para la selección y el arranque. Reinicia si no quedan 35 s completos. En la serie larga añade margen de arranque y vuelve al inicio de la fuente antes de cada pasada. Evita cortes o bucles durante la medición. No mezcles ambas series.
2. Compara la fuente sola, la superposición sin generación y después un filtro o modo de generación por vez. Rota el orden en la serie larga. Reinicia si se pierde el foco, hay limitación térmica o cambia la ruta sin preverlo. Conserva las ejecuciones inválidas con su motivo.
3. Registra capturas, fotogramas generados y copias X11 por separado. Divide cada recuento por los segundos medidos sin incluir el calentamiento. Calcula la cadencia por fase cuando existan marcas temporales. Etiqueta los intervalos con el nombre de la fase en `interval_stage`. Las copias X11 no acreditan FPS visibles. Sin sensores deja en null las métricas físicas.

## Medición física opcional

1. Para validar marcadores y A/V usa una fuente sintética con un borde móvil, HUD fijo, identificador creciente por fotograma con paridad y un recuadro blanco simultáneo a un clic breve cada segundo. Si el vídeo de prueba carece de estas señales, usa una fuente específica con la duración del protocolo. Registra su hash. Una referencia posible en una sesión autorizada es vídeo de 30 fotogramas/s en un panel de 60 Hz con VRR desactivado.
2. Observa las transiciones físicas con una cámara externa calibrada a ≥4× el refresco o sensores sincronizados equivalentes. Cuenta cada refresco una vez y elimina muestras duplicadas de la cámara. Contrasta identificadores y movimiento con la fuente. Distingue originales, intermedios, repetidos, ausentes y ambiguos. Un identificador ilegible por sí solo no demuestra interpolación. Registra daños del marcador y estelas del HUD.
3. Mide la latencia desde el disparo de la fuente visible en un LED de referencia sincronizado hasta la primera luz correspondiente del panel en una línea fija. Usa un reloj de adquisición común y resta los retardos calibrados de los sensores. Empareja solo identificadores originales. Para A/V calcula con el mismo reloj el inicio del audio menos el destello asociado, positivo si el audio llega tarde. Informa de la deriva entre inicio y fin y compara con la fuente sola. Sin instrumentación sincronizada deja las métricas físicas en null.

## Resumen de resultados

Con instrumentación física, cuenta fotogramas visibles únicos por segundo medido. Calcula la cadencia entre transiciones visibles únicas consecutivas y conserva las pausas largas. Para intervalo, latencia y A/V con signo, ordena los milisegundos válidos por ejecución y toma la posición desde uno `ceil(p × n)` para p = 0,50, 0,95 y 0,99. Indica n, exclusiones e incertidumbre temporal. Compara medianas y rangos entre repeticiones. Muestrea cada segundo el RSS del proceso y la VRAM atribuible. Registra máximos en MiB y alcance del contador. Separa la memoria compartida y usa null si falta VRAM por proceso.

## Microprueba solo de captura — desarrollo, 31 de diciembre de 2026

KWin/XWayland privado por software, Intel Core i5-11400H, núcleo CachyOS 7.3.8, KWin 6.8.4, Mesa 26.3.1, XWayland 24.1.15; llvmpipe/lavapipe seleccionados. Fuente cambiante determinista de 1280×720; dibujo y verificación RGB fuera del cronometraje; 8 calentamientos y 32 capturas medidas en cada proceso nuevo, orden ABBA. Sin capa de salida visible ni interpolación. MIT-SHM realmente seleccionado en ambos bloques experimentales, sin retorno a GetImage. [Reproducir](../../frost-ui/desktop/tests/run-capture-microbench.sh) con el ejecutable de pruebas de escritorio combinado como se indica en [Verificación](verification.md).

| Fase (64 muestras por ruta) | GetImage mediana / p95 | MIT-SHM mediana / p95 |
|---|---:|---:|
| Tiempo total de read_changed | 3,608 / 4,475 ms | 2,121 / 2,525 ms |
| Captura | 3,581 / 4,452 ms | 2,105 / 2,509 ms |
| Lectura | 1,966 / 2,413 ms | 0,574 / 0,725 ms |
| Conversión RGB | 1,396 / 1,679 ms | 1,408 / 1,588 ms |
| Pico RSS del proceso de pruebas (dos bloques) | 27.348 / 27.352 KiB | 23.664 / 23.784 KiB |

Las razones pareadas de mediana GetImage / MIT-SHM fueron 1,671× y 1,746×. Indica una mejora en la ruta de captura de esta sesión por software; no mide FPS del juego, memoria del compositor/servidor, PSS, presentación física ni generación GPU. Mantener la ruta opcional hasta repetirla con cargas reales relevantes.

## Formato de intercambio

Un objeto JSON por repetición y eventos CSV opcionales. La plantilla no contiene mediciones. Usa null para campos no disponibles y celdas vacías en CSV. Usa un identificador opaco, dimensiones como `1280x720` y estado `pending`, `rejected`, `invalid` o `measured`. Registra nanosegundos relativos por reloj y fase `source`, `capture`, `generated`, `copy`, `display`, `audio` o `memory`. Nunca restes tiempos de relojes sin sincronizar. Comparte solo campos depurados, sin rutas, nombres de equipo, números de serie, títulos de ventana ni grabaciones del escritorio.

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
