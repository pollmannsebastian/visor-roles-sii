# Principios de Eficiencia e Ingeniería — Visor de Roles (v4.0+)

> **Norte del proyecto:** *Tomar siempre el camino matemáticamente más corto entre el dato crudo y la decisión del usuario, con cero pérdida de exactitud y cero roce en la interfaz.*  
> Cada segundo de espera eliminado y cada tecnicismo invisible hacen un producto radicalmente mejor.

---

## 1. El Camino Más Corto (Zero-Redundancy & Single-Pass)

1. **Prohibido el doble viaje por disco (`Zero-Temp`):**
   - Nunca descomprimir gigabytes a carpetas temporales (`%TEMP%`) para volver a leerlos, agruparlos y recomprimirlos.
   - Todo archivo comprimido (`.zip`, `.gz`) se procesa **en una sola pasada en streaming** directamente en memoria hacia su representación binaria final.
2. **Descarte temprano en $O(1)$ (*Early Rejection*):**
   - Antes de decodificar texto, separar columnas o asignar memoria en una fila nacional (decenas de millones de registros), evaluar el prefijo con una tabla plana en caché L1 (ej. `comuna_lut: [u16; 65536]`).
   - Las filas fuera del ámbito activo deben descartarse en **menos de 5 instrucciones de CPU** y **cero asignaciones en el heap**.
3. **Idempotencia por firma exacta (`0 ms` cuando nada cambió):**
   - Cada etapa persiste una firma liviana (`tamaño + fecha de modificación + versión de formato`). Si la firma coincide y el archivo destino es íntegro, el costo de actualización debe ser **0 ms**.

---

## 2. Diseño Orientado a Datos y Caché de CPU (Data-Oriented Design)

1. **Bloques contiguos y SIMD (`memchr`) en lugar de línea por línea:**
   - En bucles de millones de filas, escanear bloques de `1–8 MB` sobre `&[u8]` usando búsqueda vectorizada (`memchr`) y separar campos por índices de bytes en arreglos de pila (`stack`), nunca con `String`, `Vec<&str>` ni `.replace()` por fila.
2. **Arreglos planos (*SoA*), grafos *CSR* y Arenas de texto:**
   - Empaquetar coordenadas, cajas delimitadoras (`AABB`), métricas de filtro y nodos societarios en vectores contiguos (*Struct of Arrays* y *Compressed Sparse Row*) sin punteros dispersos (`Vec<String>`).
   - Deduplicar cadenas repetidas (direcciones, giros, nombres, construcciones y suelos idénticos entre semestres) mediante *String/Block Arenas*.
3. **Indexación espacial y búsqueda logarítmica u $O(1)$:**
   - Consultas geométricas con **árboles espaciales ordenados por curva de Hilbert** (*Scale-Aware Hilbert BVH*) o grillas uniformes para cruces masivos punto-en-polígono, con colapso automático de geometrías menores a 1 píxel.
   - Consultas por clave (`ROL`, `RUT`) mediante claves enteras empaquetadas (`u64` / `u32`) y búsqueda binaria o tablas planas, evitando `HashMap<String, _>` en rutas críticas.
   - Historiales pesados leídos bajo demanda desde disco ($O(\log N)$ con `seek`) + caché acotada en RAM.

---

## 3. Ingesta Masiva Confiable y Atómica (Cero Corrupción de Caché)

1. **Atomicidad estricta (`*.building` / `*.tmp` → `rename`):**
   - Ningún índice, base de datos ni manifiesto de caché se escribe directamente sobre su ruta final. Si el proceso se cancela, falla o pierde energía a mitad de camino, jamás debe quedar un archivo parcial marcado como válido (*cache poisoning*).
2. **Nunca silenciar errores de E/S al construir cachés:**
   - Un error de lectura, descompresión o disco lleno debe abortar la escritura del manifiesto y reportarse con claridad; nunca guardar un caché vacío o truncado como si estuviera completo.
3. **Cargas masivas en bases locales (SQLite Bulk-Load):**
   - Construir sobre un archivo temporal con `locking_mode = EXCLUSIVE`, `synchronous = OFF`, `journal_mode = MEMORY`, `temp_store = MEMORY`, `cache_size` amplio y **una transacción grande** con sentencias preparadas (`PreparedStatement`) reutilizadas.
   - **Tolerancia total a duplicados de origen:** las nóminas públicas traen filas repetidas o rectificadas para un mismo `(RUT, año)`. Siempre deduplicar en memoria o usar claves primarias con resolución determinista (`ON CONFLICT DO UPDATE` / conservar el registro más completo) **antes** o en lugar de fallar al final creando un `UNIQUE INDEX`.

---

## 4. Paralelismo Calibrado al Hardware Real

1. **Acumuladores locales por hilo (*Thread-Local*), cero `Mutex` en el bucle caliente:**
   - Cada hilo procesa archivos o comunas independientes en sus propias estructuras locales y solo fusiona resultados al terminar su lote.
2. **No saturar el almacenamiento con escrituras simultáneas innecesarias:**
   - Ajustar la concurrencia a los núcleos reales disponibles manteniendo la interfaz fluida a 60 FPS en todo momento.

---

## 5. Experiencia Humana Sin Fricción ("Regla de los 60 Años")

1. **Cero jerga de programación dentro del programa:**
   - El usuario final busca evaluar campos, propiedades, avalúos, aguas, suelos, clima y dueños; **nunca** debe leer palabras internas como *Rust*, *Python*, *SQLite*, *BVH*, *Hilbert*, *shards*, *pack v2*, *fidx*, *SoA*, *CSR*, *SIMD*, *ArcGIS* o *threads*.
2. **Mensajes claros, accionables y tranquilos:**
   - Todo estado, botón, progreso y aviso de error debe redactarse en español simple y directo (por ejemplo: *"Preparando historial catastral de Linares (3 de 10)..."* en vez de *"Construyendo shard catastro.cbin + fidx..."*).
3. **Fluidez total (*Seamless UX*):**
   - Ninguna descarga, lectura ni cruce puede congelar el mapa. Todo corre en segundo plano con progreso real, botón de cancelar inmediato y recarga automática al terminar.
