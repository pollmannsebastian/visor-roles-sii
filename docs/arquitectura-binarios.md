# Arquitectura de Formatos Binarios

El visor nativo en Rust consume cuatro formatos binarios compactos *little-endian* pensados para carga instantánea y mínimo uso de RAM:

1. **`roles.bin` (`ROLESBN1` v1)**
   - Cabecera de 64 bytes (`origin_mx`, `origin_my`, conteos de comunas, propiedades, polígonos, anillos, vértices y arena UTF-8).
   - Coordenadas en metros Web Mercator (`EPSG:3857`) relativos al centro del dataset en `f32` (~1,5 cm de precisión).
   - Indexado en `ScaleHilbertBvh` de 3 estratos con ordenamiento LSD Radix Sort `O(N)`.

2. **`catastro.bin` (`CATASTV1` v1)**
   - Lectura *lazy* `O(log N)` directamente desde disco con caché LRU de 64 predios.
   - Agrupa snapshots históricos semestrales (2018–2026) provenientes de Serie Agrícola (`A`/`AL`), Serie No Agrícola (`N`/`NL`) y Rol de Cobro (`RC`).
   - Deduplica construcciones, suelos agrícolas y textos en arena UTF-8.

3. **`entorno_v2.bin` (`ENV2BIN1` v3)**
   - Cabecera de 176 bytes incluyendo `origin_mx`, `origin_my` para alineación automática con `roles.bin`.
   - Almacena flags por predio (Radio Urbano, Riesgo PRC, Humedales, Frutales CIREN, Bosque Nativo/Plantación/Agrícola CONAF, Remate TGR), tablas de zonas PRC/remates y polígonos overlay vectoriales.

4. **`notas.bin` (`NOTASBN2` v2)** y **`cambios_usuario.txt`**
   - `cambios_usuario.txt` (UTF-8, delimitado por tabuladores) es la fuente de verdad editable por el usuario en vivo: `META`, `GEOM`, `GROUP` y `COLOR`, ordenados numéricamente por `(comuna, manzana, predio)`.

