# Diagnóstico de tirones del compositor — diseño corto

## Para qué

En la prueba de 1 hora (`docs/rendimiento.md`) hubo un tirón de unos 200 ms en el segundo
1200: el hilo del compositor se despertó tarde y saltó 6 imágenes. La CPU de Onda bajó en ese
segundo, así que el hilo esperaba algo, pero no sabemos qué. El objetivo es que, la próxima vez
que pase, el registro diga en una línea qué etapa se llevó el tiempo y si el hilo trabajaba o
esperaba.

## Objetivos

- Medir siempre, con coste despreciable, cuánto dura cada etapa de cada vuelta del bucle.
- Avisar con una sola línea `log::warn!` cuando una imagen llega más de 100 ms tarde,
  nombrando la etapa dominante y el tiempo de CPU del hilo en esa ventana.
- No llenar el registro: como mucho un aviso cada 10 s, con la cuenta de los que se callaron.

## Fuera de alcance

- Corregir la causa del tirón (eso llega cuando el aviso la señale).
- Trazas ETW, Tracy u otras herramientas externas.
- Cambiar el reloj del bucle, las prioridades o el temporizador.

## Anti-objetivos

- Que la medición, siempre activa, cueste algo visible por imagen.
- Avisos en un arranque, en un cambio de emisión o al volver de «nada que dibujar»: ahí el
  reloj se reinicia a propósito y no es un tirón.

## Enfoques considerados

- **A (elegido): tiempos por etapa siempre activos y aviso sólo en el tirón.** Unas pocas
  lecturas del reloj por imagen y una lectura del tiempo de CPU del hilo. Es barato, no requiere
  instalar nada y dice esperando o trabajando.
- B: trazas de Windows (ETW) o Tracy. Lo dicen todo, pero exigen herramientas y analizar
  capturas a mano.
- C: dejar sólo `ONDA_FRAME_TIMINGS=1`. Escribe unas 108 000 líneas por hora y no distingue
  si el hilo esperaba.

## Cómo funciona

- **Etapas** de cada vuelta:
  - leer la escena y los ajustes (bloqueos incluidos);
  - armar la imagen y enviarla a la GPU;
  - **esperar a la GPU** (`complete_render`), separada de armar;
  - publicar la vista previa;
  - entregar a los codificadores;
  - **dormir de más**: lo que se durmió por encima de lo pedido.
- **Ventana medida:** desde la imagen anterior hasta que se despierta para la actual, es decir,
  el trabajo de la imagen anterior más lo que pasó después: la lectura de la escena, el
  descanso pedido y lo que se durmió de más. Lo que no cae en ninguna etapa se informa como
  «otros».
- **Retraso:** el momento en que el hilo se despierta menos el momento en que debía hacerlo
  (`next`). Si supera los 100 ms, hay tirón.
- **CPU del hilo:** `platform::process::thread_cpu_time()` (`GetThreadTimes` del hilo actual),
  como diferencia en la misma ventana. Si la CPU es menos de la mitad de la ventana, el aviso
  dice «esperando»; si no, «trabajando».
- **Aviso** (una línea, en español):
  `tirón: la imagen llegó 182 ms tarde (6 saltadas); se fue en esperar a la GPU 176 ms; el hilo esperaba (CPU 2 ms de 213 ms); armar 4, GPU 176, vista previa 1, codificar 1, leer escena 0, dormir de más 0, otros 1 ms`
- **Límite:** un aviso cada 10 s como mucho; el siguiente añade «(+N tirones callados)».
- **`ONDA_FRAME_TIMINGS=1`:** sigue escribiendo una línea por imagen, pero con la espera a la
  GPU en su propia columna.
- **Reinicios:** el arranque de una emisión y el «nada que dibujar» reinician la ventana sin
  avisar.

## Dónde vive

- La lógica pura (etapas, ventana, decisión, texto y límite) va en `src/engine/core/hitch.rs`,
  sin GPU ni reloj real, y se prueba con tiempos sintéticos.
- El bucle (`compositor_loop` en `src/engine/core.rs`) sólo anota tiempos y llama a esa lógica.
- La lectura de CPU del hilo va en `crates/platform/src/process.rs` (todo lo `unsafe` vive ahí).

## Pruebas

- Puras: cada etapa inflada en 150 ms hace que el aviso la señale; sin retraso no hay aviso;
  varios tirones seguidos dan un solo aviso con la cuenta; CPU alta dice «trabajando» y baja
  dice «esperando».
- Del motor: con un gancho sólo de pruebas que detiene una etapa 150 ms, el aviso registrado
  nombra esa etapa. Esto se prueba en las etapas que el motor alcanza en las pruebas.
- Plataforma: el tiempo de CPU del hilo crece con trabajo y casi no crece al dormir.
- Manual: emisión de 10 minutos al servidor local, registro limpio y sin coste visible.

## Lo que decide quien lo construye

- Nombres internos de tipos y funciones.
- Cómo se inyecta el gancho de pruebas y cómo se recogen los avisos en las pruebas del motor.
- El límite de 10 s puede ser configurable sólo en pruebas para que una prueba del motor vea
  varios avisos seguidos.
