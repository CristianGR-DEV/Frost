# Hoja de ruta de Frost

[English](../en/roadmap.md) · [README](../../README.es.md) · [Pruebas de rendimiento](benchmark.md) · [Verificación](verification.md)

Frost es una aplicación prealfa para Linux escrita en Rust. Busca que el reescalado y la interpolación de fotogramas sean prácticos tanto en gráficas dedicadas como en equipos modestos, incluidas gráficas integradas antiguas. El reescalado y la generación de fotogramas deben funcionar por separado o simultáneamente. La hoja de ruta prioriza mejoras medibles antes de añadir complejidad.

## Evidencia actual

La versión de desarrollo supera 359 pruebas predeterminadas, incluidas 150 de escritorio; la configuración combinada de escritorio con asincronía, escalado GPU, salida ampliada y captura compartida supera 168. Las pruebas CI y de software no acreditan el rendimiento en hardware. Una microprueba SSE2 del escalado vertical en CPU obtuvo una aceleración de 2,65× con filas de 1280 píxeles y 2,79× con filas de 1920 frente al equivalente escalar. Son aceleraciones del núcleo de cálculo, no FPS de la aplicación.

El selector gráfico experimental de GPU conserva un UUID estable de dispositivo y controlador y transmite la GPU elegida al generador. El modo automático requiere un único adaptador elegible; las opciones ausentes o ambiguas se indican en vez de sustituir silenciosamente el dispositivo. Con la función opcional de escalado GPU, el selector combina la detección física de ambas etapas por el par UUID exacto. En modo solitario de escalado sobre ventana, una GPU explícita con Vecino más cercano, Entero o Bilineal selecciona el trabajador espacial acotado; informa del dispositivo real solo después de comprobar la copia y vuelve explícitamente a CPU equivalente si no está disponible, ocupado o se retrasa. La selección automática, los filtros solo CPU y la generación simultánea mantienen el reescalado CPU en esta revisión. La detección física en un equipo híbrido Intel UHD/RTX 3050 Laptop identificó ambos como adaptadores candidatos para las dos etapas; es una comprobación de propiedades, no una prueba sostenida de renderizado GPU.

El piloto asíncrono X2 opcional (función de compilación y activación explícita, dispositivo fijado y procesamiento interno acotado) tiene un único trabajador Vulkan independiente, referencia de originales con idéntico retardo, finalización de fence comprobada y manejo explícito de la ausencia de contador GPU. Descarta resultados obsoletos, preserva la planificación de originales y exige una ganancia de salida atribuible en vez de asumir que los fotogramas generados son visibles. Superó las pruebas CPU, pero todavía no se ha validado con interpolación sostenida en hardware. La reproducción predeterminada no cambia. La variante nativa de mosaicos estáticos solo se compila: 435.078 comprobaciones de RGB y etiquetas sintetizados en la referencia CPU, sin afirmar rendimiento GPU.

La ruta síncrona CPU limita la carga RGB pendiente y puede retornar al reescalado de originales, tras confirmar la retirada de la capa, ante un error de memoria exclusivo de generación. La prueba privada XWayland por software verificó ambas rutas a 401×201 con igualdad exacta de píxeles, cambios recientes, recuperación del watchdog y cierre limpio. La microprueba ABBA solo de captura a 720p midió medianas de 3,608 ms (GetImage) frente a 2,121 ms (MIT-SHM). Son medidas de la fase de captura por software, no de presentación física, cero copias ni FPS de la aplicación. Consulta [Pruebas de rendimiento](benchmark.md) y [Verificación](verification.md).

## P0 — Presentación fiable y medición

- Completar las pruebas de captura y presentación sobre la ventana original en entornos X11/XWayland compatibles; gestionar foco, redimensionado, pantalla completa, cancelación y pérdida del dispositivo. Retirar automáticamente las superposiciones desactualizadas y devolver la aplicación subyacente al usuario.
- Establecer mediciones A/B reproducibles de extremo a extremo con entradas idénticas: reescalado de vídeo, generación de fotogramas y ambos juntos. Distinguir capturados, originales y generados realmente presentados, descartes, latencia y consumo. No confundir fotogramas copiados con mostrados.
- Validar la selección de dispositivos y las cargas sostenidas en gráficas AMD, NVIDIA e Intel. Identificar las configuraciones incompatibles o no probadas. Mejorar por separado la captura y la presentación en Wayland nativo, respetando el consentimiento del portal y la identidad de la ventana objetivo.

- La captura mediante el portal de Wayland nativo no otorga permiso para sustituir la superficie de otro cliente. Investigar la integración específica del compositor en sesiones aisladas; de lo contrario, indicar presentación no compatible en vez de abrir un visor ajeno o capturar el monitor. Véanse el [protocolo Wayland](https://wayland.freedesktop.org/docs/book/Protocol.html) y el [portal ScreenCast](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html).

- Ofrecer un selector visible de GPU de trabajo con identidad estable del dispositivo y controlador Vulkan, estado CPU/no disponible explícito y sin sustitución silenciosa. Seleccionar la misma GPU verificada para interpolación y reescalado GPU cuando sea compatible, incluidos sistemas híbridos de integrada y dedicada. El modo de solo reescalado en ventana ya está conectado experimentalmente; el escalado GPU simultáneo con interpolación aún requiere un planificador compartido, alternativa equivalente para originales y validación física. Medir el transporte entre dispositivos antes de afirmar mejoras.

## P1 — Motor de bajo consumo

- Reutilizar búferes de GPU de forma segura, acotar las operaciones pendientes, adaptarse a la presión de memoria y medir los picos reales de RAM y VRAM. Tratar los presupuestos del controlador como estimaciones.
- Implementar transporte residente en GPU cuando sean compatibles la memoria externa, el formato y la sincronización. Mantener una alternativa explícita mediante copias; medir el transporte en vez de asumir que no existen copias.
- Integrar alternativas portables en CPU y núcleos SIMD seleccionados en tiempo de ejecución. Evitar requisitos obligatorios de funciones gráficas modernas. Permitir el reescalado aunque no esté disponible la interpolación.
- Adaptar la resolución interna a la pantalla seleccionada y a las capacidades detectadas del hardware, sin un límite fijo de 1440p. Asignar recursos gráficos dinámicamente solo cuando la cadencia, los FPS netos presentados y la latencia compensen el coste. Reducir el procesamiento de forma controlada cuando no lo hagan.

## P2 — Calidad y facilidad de uso

- Detectar conservadoramente las regiones estáticas y el HUD, conservar solo el historial útil e invalidarlo al cambiar la escena. Activar esta optimización únicamente después de medir el ahorro neto y la conservación del detalle fino y del movimiento.
- Refinar la interpolación de movimientos complejos, oclusiones y cambios de escena. Validar por separado los modos 2×, 3× y 4×; no asumir que un multiplicador mayor siempre sea mejor.
- Mantener perfiles relativos a la pantalla, controles accesibles y superposiciones ligeras, con gráficas suavizadas y contadores fiables de FPS originales, generados y de salida. Identificar las métricas no disponibles como tales.

## P3 — Investigación opcional

Evaluar una red neuronal pequeña para refinar el flujo óptico o su nivel de confianza como complemento opcional de la interpolación clásica. Entrenarla por separado con referencias sintéticas y grabaciones autorizadas de alta frecuencia, reservando escenas y juegos para la evaluación. Incorporarla únicamente si la calidad visual y el coste integral la justifican, sobre todo en gráficas integradas. La operación básica no requerirá ningún modelo neuronal.

## Condiciones de publicación

Integrar los cambios de desarrollo en la rama principal únicamente después de pruebas reproducibles, comprobaciones pertinentes de funciones y hardware, pruebas de regresión y funcionamiento sostenido, y una matriz documentada de compatibilidad. La distribución también requiere guías bilingües de compilación y resolución de problemas, revisión de licencias y avisos de terceros, e instalación y desinstalación fiables. Publicar capacidades medidas, limitaciones claras y condiciones de las pruebas; superar CI por sí solo no implica compatibilidad de hardware ni rendimiento en tiempo real.
