# gpui-pre-windows 0.3.12 parcheado

Copia de `gpui-pre-windows` 0.3.12 (crates.io) con un cambio: el renderer Direct3D 11 dibuja
las superficies (`PaintSurface`). En el original, `draw_surfaces` estaba vacío en Windows y
`paint_surface` sólo existía en macOS (`CVPixelBuffer`). Onda lo usa para la vista previa:
el compositor deja cada frame en una textura compartida de la GPU y la ventana la dibuja
sin copiarla a la CPU. Se quitaron `Cargo.toml.orig` y `Cargo.lock`; el resto es la copia
tal cual. Archivo tocado: `src/directx_renderer.rs`.

Va junto con cambios en `vendor/gpui-pre` (ver su `ONDA.md`):

- `SharedTexture { handle, width, height }`, una textura BGRA de otro dispositivo
  compartida con un handle «legacy» (`IDXGIResource::GetSharedHandle`).
- `SurfaceSource::D3D11` y `surface()` para Windows, y `Window::paint_surface(bounds, SharedTexture)`.
- `PaintSurface::shared_texture`.
- `shared_surface_status()`, `report_shared_surface()` y `reset_shared_surface_status()`.

## El dibujado (`draw_surfaces`)

- **Apertura:** cada textura se abre con `OpenSharedResource` en el dispositivo de la
  ventana. Se comprueba que es BGRA del tamaño anunciado y se le crea una vista. Las
  abiertas se guardan por handle y se olvidan tras 120 frames sin dibujarse (el productor
  cambia de textura al cambiar el tamaño del preview).
- **Sincronización:** con el `IDXGIKeyedMutex` de la textura, clave 0 al tomarlo y al
  soltarlo. La ventana espera como mucho 8 ms; si no lo consigue, ese frame no dibuja la
  superficie. Lo suelta después de encolar el dibujo, y el keyed mutex ordena el acceso en
  la GPU.
- **Dibujo:** un `PolychromeSprite` que cubre la textura entera, con el shader de los
  sprites de color. El shader normaliza la posición del tile con `GetDimensions`. Usa un
  pipeline propio (`surface_sprites`), porque el buffer de `poly_sprites` ya tiene los
  sprites de la escena subidos antes de recorrer los lotes.
- **Avisos:** al abrir cada textura se llama a `report_shared_surface(ok)`. Si nunca se ha
  podido abrir ninguna, por ejemplo porque la ventana está en otra GPU,
  `shared_surface_status()` pasa a `Failed` y Onda vuelve a la copia a la CPU. Un fallo
  después de haber funcionado (un handle viejo) no cambia el estado.
- **Dispositivo perdido:** se olvidan todas las texturas abiertas.

`IDXGIKeyedMutex::AcquireSync` de windows-rs 0.62 convierte `WAIT_TIMEOUT` (un código de
éxito) en `Ok`. Por eso los dos lados llaman a la vtable y comparan con `S_OK`.

Lo comprueba `the_window_paints_the_shared_preview_texture` (`src/ui/ui_tests/shared_surface.rs`,
`#[ignore = "hw"]`). Abre una ventana real oculta, sin mostrarla y sin foco, y renderiza a
una imagen, sin presentar, una escena con una superficie que publicó el ring del motor. El
color tiene que llegar a toda la superficie. Con un handle inválido el estado tiene que
pasar a `Failed`. Con `draw_surfaces` vacío, la prueba falla.

## Al actualizar gpui-kit

Si gpui-kit pasa a otra versión de `gpui-pre-windows`, el parche deja de aplicarse (cargo
avisa de que no se usa). Hay dos opciones:

- Borrar `vendor/gpui-pre-windows` y su línea de `[patch.crates-io]` y de `[dev-dependencies]`
  en `Cargo.toml`. Sin el parche nadie dibuja las superficies, `shared_surface_status()` se
  queda en `Unknown` y, tras 60 repintados sin respuesta (`SHARED_PREVIEW_PATIENCE` en
  `src/ui/main_view.rs`), Onda vuelve a la copia a la CPU.
- Copiar la versión nueva y aplicar otra vez los cambios. Están marcados con «Onda» en los
  comentarios de `src/directx_renderer.rs`.
