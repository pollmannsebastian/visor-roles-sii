# Visor de Roles Prediales (SII Chile)

Herramienta ultrarrápida y liviana para descargar la **Cartografía Digital oficial del Servicio de Impuestos Internos (SII)** de cualquier comuna de Chile y visualizar decenas de miles (o millones) de polígonos prediales sobre imagen satelital en una app nativa escrita en **Rust**.

> **Privacidad:** este repositorio contiene únicamente el código fuente. Tus archivos personales (`Propiedades.kml`, anotaciones, ediciones, `roles.bin`, `notas.bin`, ZIPs descargados y cachés de mapa) están protegidos en `.gitignore` y nunca se suben a GitHub.

---

## Características principales

- **Descargador oficial del SII (`scripts/descargar_sii.py`)**
  - Cero librerías externas (solo Python estándar).
  - Consulta dinámicamente el catálogo oficial de comunas del SII (`funciones_comunas.js`).
  - Descarga incremental inteligente (`HEAD`: ETag / Last-Modified / Content-Length) + validación de integridad ZIP.
  - Descarga por lista configurable, por región o todo Chile (`--todas`).
- **Exportador binario ultracompacto (`scripts/exportar_binario.py`)**
  - Reproyecta UTM 19S (`EPSG:32719`) → Web Mercator (`EPSG:3857`) relativo en `f32` (~1,5 cm de precisión).
  - Usa `array('d'/'f')` en C y `struct.Struct` precompilados + arena UTF-8 deduplicada.
  - `79.251` polígonos pesan solo **12,77 MB** (vs 71,7 MB en KML).
- **Procesador paralelo ultrarrápido de Detalle Catastral y Rol de Cobro (`scripts/procesar_catastro.py`)**
  - Cero librerías externas (solo Python estándar).
  - Unifica y homogeneiza **Serie Agrícola** (`BRORGA2441A/AL`, `BRTMPCATASA/AL`), **Serie No Agrícola** (`BRORGA2441N/NL`, `BRTMPCATASN/NL`) y **Rol de Cobro** (`BRTMPNACROL*` / ancho fijo 117 chars) para todos los semestres **2018–2026**.
  - **Inspección previa de comunas** desde `roles.bin` (o `--comunas`) antes de abrir los dumps, **extracción y parseo paralelo multi-núcleo** (`ProcessPoolExecutor`) con **pre-filtro SIMD en C** (`bytes.find` sobre bloques de 8 MB, **4,2× más rápido** en extracción) y **caché incremental** (`data/catastro/.catastro_cache.json`) que omite en `0,0 s` archivos/periodos ya procesados (`--forzar` para re-procesar todo).
  - Convierte superficies de suelo agrícola (`ha × 100`) y terrenos no agrícolas (`m²`) a un esquema común (`terreno_m2` / `ha`), y respeta diferencias oficiales (p. ej. destino `P` = **Casa Patronal** en Serie Agrícola, `4R`–`8R` riego, etc.).
  - Genera la base depurada (`data/catastro/catastro_general.sqlite`) y filtra únicamente los roles visibles en `roles.bin` hacia **`visor_roles/data/catastro.bin` (`CATASTV1`)**, deduplicando construcciones, suelos y textos entre semestres.
- **Visor nativo en Rust (`visor_roles/`)**
  - **Índice espacial Hilbert BVH multi-escala de 3 estratos (`src/spatial.rs`)**: estratificación urbano/mediano/rural, LSD Radix Sort $O(N)$ paralelo, poda en 1 ciclo CPU por bitmask de comunas/destinos y rangos SoA de superficie/avalúo, más colapso jerárquico $O(1)$ de subárboles sub-píxel.
  - **Caché de escena GPU retenida con overscan (`src/render.rs`)**: reuso zero-copy `Arc<Mesh>` y `Arc<Galley>` en reposo/hover/edición, traslación directa al panear, motor sin picos de miter (Liang-Barsky), triangulación analítica rápida para polígonos convexos y decimación colineal adaptativa.
  - **Pop-up de Detalle Catastral e Historial (`src/catastro.rs`, tecla `D`)**: lectura *lazy* `O(log N)` directamente desde disco + caché LRU de 64 predios (**~0 MB RAM** aunque el archivo cubra todo Chile 2018–2026). Incluye **selector separado de Año y Semestre**, **4 tarjetas KPI con `Δ%`** en grilla fija redimensionable (sin auto-expansión), gráfico interactivo de evolución histórica (clic en barra para saltar al periodo), tablas con scroll horizontal de **Construcciones** (múltiples líneas, material, calidad, año, `m²`/`m³`, pisos, condición especial), **Suelos agrícolas** (riego/secano con barra `%`) e **Historial completo**. Cuando seleccionas múltiples roles (`Shift+Clic`) o una **fusión**, muestra automáticamente la **vista consolidada** (deduplicando roles con múltiples polígonos, sumando avalúos/contribuciones/terreno/construcciones/suelos por clase y añadiendo columna `ROL`), con botón para alternar entre **Consolidado** y **Solo este rol**.
  - **Filtros combinables y desacoplables en pop-up**: por comuna, carpetas, **Avalúo Fiscal (CLP)**, **Tamaño del Terreno (`ha`/`m²`)** y **Destino SII multi-selección**. Cada sección tiene botón `↗ Pop-up` (redimensionable y arrastrable, vuelve al panel al cerrarla) y botón global **`✖ Limpiar filtros`** a mano.
  - **Calculadora emergente (`src/calc.rs`, tecla `K`)**: formato chileno, porcentaje inteligente (IVA/comisión), teclado numérico y botones rápidos para cargar hectáreas, `m²` o avalúo del predio seleccionado.
  - **Tiles satelitales asíncronos (`src/tiles.rs`)**: Esri World Imagery, OpenStreetMap y Esri Topo con workers `Condvar` (0% CPU en reposo), caché LRU en RAM (320 tiles), caché en disco y detección automática de placeholders *"Map data not yet available"*.
  - **Edición instantánea con auto-guardado**: 1 clic sin zoom automático, editar nombre/carpeta/comentarios/links (sincronizando todos los polígonos de roles duplicados), editar vértices, `Shift+Clic` / `Ctrl+Clic` para editar en lote o fusionar roles, `Ctrl+Z` (100 pasos), colores por carpeta y regla de medición.
  - **App GUI limpia en Windows**: abre sin ventana de consola (`windows_subsystem = "windows"` en release).
- **Integraciones V2 — Entorno de Oportunidades (`scripts/descargar_entorno_v2.py` + `src/entorno.rs`, rama `v2`)**:
  - **Radio Urbano real, PRC y Áreas de Riesgo (MINVU)**: descarga únicamente las comunas presentes en `roles.bin` (`PRC_Maule` + respaldo `Limites_Urbanos`), con botón **`Radio urbano`** de 1 clic en la barra superior, capas opcionales para **Humedales** y **Riesgo PRC**, y distancia al borde urbano por predio.
  - **Catastro Frutícola 2024 (CIREN)**: cruce exacto por `ROL` con especies frutícolas y filtros por especie (`bitmask` `u32`).
  - **Uso de la Tierra 2021 (CONAF) y Humedales Urbanos (MMA)**: bosque nativo, plantación, uso agrícola y cercanía/pertenencia a humedales (`≤200 m` o excluir).
  - **Remates TGR por contribuciones impagas**: extracción rápida opcional vía Playwright (`scripts/descargar_remates_tgr.py`) o importación CSV/TSV/JSON desde `data/entorno/remates_tgr.csv`, resaltado magenta en mapa, filtro `Solo en Remate TGR`, **tarjeta de remate dentro del pop-up de Catastro** (individual y consolidada) y asignación automática del **deudor como dueño** por defecto (sin sobrescribir ediciones manuales). *(No incluye credenciales ni API keys embebidas.)*
  - **Diferencia de superficie Polígono vs SII (`Δ%`)**: métrica `(Polígono − SII) / SII × 100` (agrupando roles con múltiples polígonos) visible en la ficha y en el pop-up de Catastro, filtrable con signo o en valor absoluto `|Δ%|`.
  - **Paños hermanos (`SiblingIndex` en `src/catastro.rs`)**: detecta posibles predios relacionados en el mismo entorno por `Rol Padre`, `Bien Común 1/2` o dirección específica compartida dentro de la misma `(comuna, manzana)`, mostrando hasta **3** en la ficha con botón **`Ver todos (+K más)`**.

---

## Versiones (Git)

- **V1 (`tag v1.0` / rama `main`)**: visor base completo + Detalle Catastral 2018–2026, filtros avanzados y ventanas independientes siempre al frente.
- **V2 (rama `v2`)**: suma `entorno_v2.bin` (Radio Urbano/PRC, Frutales CIREN, Humedales CONAF/MMA, Remates TGR por CSV/JSON) y **Paños hermanos**.

---

## Estructura del proyecto

```text
.
├── config/
│   └── comunas.example.json        # Plantilla de lista de comunas
├── scripts/
│   ├── descargar_sii.py            # Descarga ZIPs cartográficos oficiales desde sii.cl
│   ├── exportar_binario.py         # Convierte ZIPs -> visor_roles/data/roles.bin
│   ├── procesar_catastro.py        # Unifica Detalle Catastral y Rol de Cobro (2018–2026) -> SQLite + catastro.bin
│   ├── descargar_entorno_v2.py     # V2: Radio Urbano/PRC (MINVU), Frutales (CIREN), Humedales (CONAF/MMA), Remates TGR -> entorno_v2.bin
│   ├── descargar_remates_tgr.py    # V2 (opcional, Playwright): extrae remates públicos de remates.tgr.cl -> remates_tgr.csv
│   ├── generar_kmz_poligonos.py    # Exportación opcional a KMZ de polígonos
│   ├── generar_kmz_roles.py        # Exportación opcional a KMZ de puntos
│   ├── cruzar_propiedades_sii.py   # Opcional: cruza tu KML personal -> notas.bin + KMZ + CSV
│   └── respaldar_datos_privados.py # Respaldo/restauración en repo privado de GitHub
├── visor_roles/                    # App nativa en Rust (eframe + egui)
│   ├── Cargo.toml
│   ├── compilar_y_ejecutar.ps1     # Compila y abre auto-detectando MSVC/SDK en Windows
│   └── src/
│       ├── main.rs                 # UI, filtros pop-up, capas V2, paños hermanos, edición, fusión y atajos
│       ├── entorno.rs              # V2: lector ENV2BIN1, overlays vectoriales y filtros de entorno
│       ├── catastro.rs             # Lector lazy CATASTV1 (O(log N) disco + LRU), SiblingIndex y pop-up histórico
│       ├── spatial.rs              # Hilbert BVH 3-tier, Radix Sort O(N) y poda por rangos/bitmasks
│       ├── data.rs                 # Lector ROLESBN1, SoA, búsqueda O(log N) y destinos SII
│       ├── render.rs               # Caché retenida GPU con overscan, MeshBatch, Liang-Barsky y Galley
│       ├── calc.rs                 # Calculadora emergente con formato chileno y atajos de predio
│       ├── edits.rs                # Persistencia de ediciones, geometrías, fusiones y colores
│       ├── geo.rs                  # Proyección Web Mercator y cámara
│       ├── notes.rs                # Lector NOTASBN2 (notas y carpetas opcionales)
│       └── tiles.rs                # Tiles satelitales async (Condvar 0% CPU), LRU y rechazo Esri
├── data/
│   ├── catastros/                  # Deja aquí los ZIP/GZ de Sismun (carpeta incluida, contenido en .gitignore)
│   ├── entorno/                    # (ignorada) Caché V2 filtrado por comuna + remates_tgr.csv/.json opcional
│   ├── sii_zips/                   # (ignorada) ZIPs cartográficos descargados del SII
│   ├── exports/                    # (ignorada) KMZ / CSV generados
│   ├── catastro/                   # (ignorada) catastro_general.sqlite depurada
│   └── personal/                   # (ignorada) Tu Propiedades.kml personal
├── .gitignore
├── LICENSE
└── README.md
```

---

## Inicio rápido

### Requisitos
- **Python 3.10+** (no requiere `pip install`).
- **Rust (`rustup`)** + en Windows, **Visual Studio Build Tools (Desktop development with C++)**.

### 1. Todo en un solo comando (recomendado)

Edita la lista `COMUNAS` arriba de `actualizar_info.py` y ejecuta:

```powershell
python actualizar_info.py
```

Eso descarga las comunas desde `sii.cl` (omitiendo las que ya estén al día), genera `roles.bin`, cruza `data/personal/Propiedades.kml` si existe, genera el KMZ de polígonos, compila `visor_roles.exe` en modo `release` y actualiza el acceso directo `Visor de Roles.lnk`.

### 2. Uso manual por script

Edita `COMUNAS_INTERES` en `scripts/descargar_sii.py` (o usa argumentos de línea de comandos):

```powershell
# Descarga las comunas de COMUNAS_INTERES y genera roles.bin en un solo paso
python scripts/descargar_sii.py --build

# Otros ejemplos:
python scripts/descargar_sii.py --listar VII
python scripts/descargar_sii.py --comunas PARRAL RETIRO SAN_JAVIER --build
python scripts/descargar_sii.py --region VII --build
python scripts/descargar_sii.py --config config/comunas.example.json --build
```

### 2. Compilar y ejecutar el visor en Rust

En **Windows**:
```powershell
cd visor_roles
.\compilar_y_ejecutar.ps1
```

En **Linux / macOS**:
```bash
cd visor_roles
cargo run --release
```

### 3. (Opcional) Cruzar un `Propiedades.kml` personal

Si tienes un KML personal con polígonos dibujados a mano, colócalo en `data/personal/Propiedades.kml` y ejecuta:

```powershell
python scripts/cruzar_propiedades_sii.py
```

Genera `visor_roles/data/notas.bin` (resaltado, carpetas, dueños, comentarios, valores y links clicables dentro del visor), `data/exports/propiedades_sii_enriquecido.kmz` y `data/exports/reporte_cruce_propiedades.csv`.

---

### 4. (Opcional) Detalle Catastral e Historial (2018–2026)

El portal oficial de **Detalle Catastral y Rol de Cobro** del SII no permite descarga anónima; **debes iniciar sesión** con tu **RUT + Clave Tributaria** o **ClaveÚnica**:

1. **Inicia sesión** en: https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO
2. **Descarga** los archivos oficiales (`.zip` / `.gz`, ej. `BRORGA2441_NAC_2026_2.zip` y `BRTMPNACROL_NAC_2026_2.gz`, desde **2018** hasta **2026**).
3. **Déjalos dentro de la carpeta `data/catastros/`** *(la carpeta viene incluida en el repositorio; los archivos que guardes dentro quedan ignorados automáticamente por `.gitignore` para que no se suban a GitHub)*.
4. **Ejecuta:**
   ```powershell
   python scripts/procesar_catastro.py
   ```
   *(O simplemente `python actualizar_info.py`, que detecta automáticamente los archivos en `data/catastros/`.)*

Esto procesa los archivos en streaming (filtrando solo las comunas/roles presentes en `roles.bin`), actualiza `data/catastro/catastro_general.sqlite` y genera `visor_roles/data/catastro.bin` (`CATASTV1`). Si más adelante agregas una comuna nueva a `roles.bin` y ya tienes los archivos en `data/catastros/`, solo vuelve a ejecutar `python scripts/procesar_catastro.py`.

---

### 5. (V2) Capas públicas gratuitas de Entorno (Radio Urbano, PRC, Frutales, Humedales y Remates TGR)

Sin iniciar sesión ni librerías externas, descarga únicamente las comunas presentes en `visor_roles/data/roles.bin`:

```powershell
python scripts/descargar_entorno_v2.py
# Para ignorar el caché local y volver a descargar:
python scripts/descargar_entorno_v2.py --forzar
```

- Genera `visor_roles/data/entorno_v2.bin` (`ENV2BIN1`) y guarda el caché filtrado en `data/entorno/`.
- Para cruzar **remates TGR por contribuciones impagas** (opcional, requiere `pip install playwright` y usa tu Google Chrome instalado o Chromium):
  ```powershell
  python scripts/descargar_remates_tgr.py --actualizar-bin
  ```
  También puedes copiar la tabla manualmente en `data/entorno/remates_tgr.csv` / `.tsv` usando [remates_tgr.example.csv](data/entorno/remates_tgr.example.csv) y volver a correr `python scripts/descargar_entorno_v2.py`. *(El proyecto no incluye ni extrae ninguna API key de `remates.tgr.cl`.)*

---

## Atajos de teclado en el visor

| Atajo / Acción | Función |
|---|---|
| `1 clic` en predio | Abre la ficha editable al instante (**sin zoom**) |
| `D` | Abrir/cerrar pop-up de **Detalle Catastral e Historial (2018–2026)** |
| `Shift + Clic` / `Ctrl + Clic` | Selección múltiple (**Editar en lote** o **Fusionar roles**) |
| `Ctrl + Z` | Deshacer última acción (hasta 100 pasos) |
| `F` | Ver todas las propiedades visibles |
| `C` | Centrar el predio seleccionado |
| `E` | Activar/desactivar edición de vértices |
| `G` | Activar/desactivar modo fusión (selección múltiple) |
| `M` | Activar/desactivar regla de medición (distancia y área) |
| `K` | Abrir/cerrar calculadora emergente |
| `H` | Mostrar/ocultar panel lateral |
| `Esc` | Cancelar herramienta activa o cerrar ficha |

---

## Respaldo privado de tus datos personales

Si quieres respaldar tus archivos personales (`data/personal/Propiedades.kml`, `visor_roles/data/cambios_usuario.txt`, `config/comunas.json`) en un **repositorio privado aparte** visible solo para tu cuenta de GitHub:

```powershell
# Respaldar cambios actuales (copia, hace commit y push a tu repo privado en data/personal_backup/)
python scripts/respaldar_datos_privados.py

# En un PC nuevo, tras clonar tu repo privado en data/personal_backup/:
python scripts/respaldar_datos_privados.py --restaurar
```

## Nota para GitHub

Antes de hacer `git push`, confirma con `git status` que no aparezcan archivos dentro de `data/catastros/` (solo `.gitkeep`), `data/entorno/`, `data/personal/`, `data/sii_zips/`, `data/exports/`, `data/catastro/`, `visor_roles/data/`, `visor_roles/cache_tiles/` ni `visor_roles/target/`. El archivo `.gitignore` ya los excluye automáticamente.
