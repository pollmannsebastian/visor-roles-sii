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
- **Visor nativo en Rust (`visor_roles/`)**
  - **Índice espacial Hilbert BVH multi-escala de 3 estratos (`src/spatial.rs`)**: estratificación urbano/mediano/rural, LSD Radix Sort $O(N)$ paralelo, poda en 1 ciclo CPU por bitmask de comunas/destinos y rangos SoA de superficie/avalúo, más colapso jerárquico $O(1)$ de subárboles sub-píxel.
  - **Caché de escena GPU retenida con overscan (`src/render.rs`)**: reuso zero-copy `Arc<Mesh>` y `Arc<Galley>` en reposo/hover/edición, traslación directa al panear, motor sin picos de miter (Liang-Barsky), triangulación analítica rápida para polígonos convexos y decimación colineal adaptativa.
  - **Filtros combinables en tiempo real**: por comuna, carpetas, **Avalúo Fiscal (CLP)**, **Tamaño del Terreno (`ha`/`m²`)** y **Destino SII multi-selección**.
  - **Calculadora emergente (`src/calc.rs`, tecla `K`)**: formato chileno, porcentaje inteligente (IVA/comisión), teclado numérico y botones rápidos para cargar hectáreas, `m²` o avalúo del predio seleccionado.
  - **Tiles satelitales asíncronos (`src/tiles.rs`)**: Esri World Imagery, OpenStreetMap y Esri Topo con workers `Condvar` (0% CPU en reposo), caché LRU en RAM (320 tiles), caché en disco y detección automática de placeholders *"Map data not yet available"*.
  - **Edición instantánea con auto-guardado**: 1 clic sin zoom automático, editar nombre/carpeta/comentarios/links (sincronizando todos los polígonos de roles duplicados), editar vértices, `Shift+Clic` / `Ctrl+Clic` para editar en lote o fusionar roles, `Ctrl+Z` (100 pasos), colores por carpeta y regla de medición.

---

## Estructura del proyecto

```text
.
├── config/
│   └── comunas.example.json        # Plantilla de lista de comunas
├── scripts/
│   ├── descargar_sii.py            # Descarga ZIPs oficiales desde sii.cl
│   ├── exportar_binario.py         # Convierte ZIPs -> visor_roles/data/roles.bin
│   ├── generar_kmz_poligonos.py    # Exportación opcional a KMZ de polígonos
│   ├── generar_kmz_roles.py        # Exportación opcional a KMZ de puntos
│   └── cruzar_propiedades_sii.py   # Opcional: cruza tu KML personal -> notas.bin + KMZ + CSV
├── visor_roles/                    # App nativa en Rust (eframe + egui)
│   ├── Cargo.toml
│   ├── compilar_y_ejecutar.ps1     # Compila y abre auto-detectando MSVC/SDK en Windows
│   └── src/
│       ├── main.rs                 # UI, filtros avanzados, edición, fusión, colores y atajos
│       ├── spatial.rs              # Hilbert BVH 3-tier, Radix Sort O(N) y poda por rangos/bitmasks
│       ├── data.rs                 # Lector ROLESBN1, SoA, búsqueda O(log N) y destinos SII
│       ├── render.rs               # Caché retenida GPU con overscan, MeshBatch, Liang-Barsky y Galley
│       ├── calc.rs                 # Calculadora emergente con formato chileno y atajos de predio
│       ├── edits.rs                # Persistencia de ediciones, geometrías, fusiones y colores
│       ├── geo.rs                  # Proyección Web Mercator y cámara
│       ├── notes.rs                # Lector NOTASBN2 (notas y carpetas opcionales)
│       └── tiles.rs                # Tiles satelitales async (Condvar 0% CPU), LRU y rechazo Esri
├── data/                           # (ignorada por Git)
│   ├── sii_zips/                   # ZIPs descargados del SII
│   ├── exports/                    # KMZ / CSV generados
│   └── personal/                   # Tu Propiedades.kml personal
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

## Atajos de teclado en el visor

| Atajo / Acción | Función |
|---|---|
| `1 clic` en predio | Abre la ficha editable al instante (**sin zoom**) |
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

Antes de hacer `git push`, confirma con `git status` que no aparezcan archivos en `data/`, `visor_roles/data/`, `visor_roles/cache_tiles/` ni `visor_roles/target/`. El archivo `.gitignore` ya los excluye automáticamente.
