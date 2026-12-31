# Verificación y distribución

[Inicio](../../README.es.md) · [English](../en/verification.md)

## Propuesta de CI

En cada solicitud de cambios a `integration/laptop`, usa dos tareas Linux independientes. Guarda las versiones de Rust, Cargo, glslc y spirv-val.

### CPU

Ejecuta las pruebas del espacio de trabajo raíz.

```sh
cargo test --workspace --locked
```

### Shaders y escritorio

Instala las bibliotecas indicadas en el README. Los scripts de compilación invocan glslc y spirv-val. Comprobar el escritorio por sí solo deja fuera vulkan-scale.

```sh
for dir in frost-render/vulkan-demo frost-render/vulkan-scale frost-render/vulkan-interop frost-ui/desktop
do
  cargo check --locked --all-targets --manifest-path "$dir/Cargo.toml" || exit 1
done
```

### GPU y sesión gráfica pendientes

Tras revisar el código, ejecuta manualmente la aplicación en una sesión aislada. Prueba Demo, cancela la cuenta atrás y comprueba pérdida de foco, recuperación y parada en una ventana X11 desechable. Registra dispositivo, controlador, ruta activa, resolución, duración y fotogramas capturados, generados y presentados. Separa software y hardware. No ejecutes código de terceros sin revisar en equipos privados.

## Distribución

El [inventario SPDX](../dependencies-spdx.csv) recoge los 269 paquetes externos de los cinco Cargo.lock, incluidos destinos opcionales. Se cotejó cada SHA-256 antes de leer la licencia de Cargo.toml. La columna SPDX normaliza la barra antigua como OR. Revisa los avisos de la selección efectiva antes de distribuir binarios.

El [HUD](../../frost-ui/desktop/src/hud.rs) usa Fira Sans Regular 4.203 integrada en [iced_graphics](https://github.com/iced-rs/iced/blob/3997291f318a8bc06fa522f5579836fb3feb94df/graphics/src/text.rs#L110-L129). No requiere instalar esa fuente. Conserva su [aviso OFL 1.1](../../packaging/FiraSans-OFL.txt). Los metadatos permiten también versiones posteriores. Iced-Icons se integra igualmente y atribuye los glifos a autores de Fontello. Falta confirmar su licencia específica antes de distribuir el ejecutable. El SVG de Frost es independiente.

## Shaders

NIS es experimental. Conserva los avisos completos.

* [AMD FidelityFX FSR1](https://github.com/GPUOpen-Effects/FidelityFX-FSR/tree/a21ffb8f6c13233ba336352bdff293894c706575) · [MIT — AMD & Michal Drobot](../../frost-render/vulkan-scale/third_party/fsr1/NOTICE.txt)
* [NVIDIA Image Scaling 1.0.3](https://github.com/NVIDIAGameWorks/NVIDIAImageScaling/tree/35e13ba316c98eeecf16f37eae70ce88019911f6) · [MIT — NVIDIA](../../frost-render/vulkan-scale/third_party/nis/NOTICE.txt)
