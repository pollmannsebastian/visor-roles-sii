# Visor de Roles Prediales — SII Chile (V3 Nacional)

Visualiza, filtra, edita, fusiona y exporta (**Excel / KMZ / KML**) decenas de miles o millones de predios oficiales del **Servicio de Impuestos Internos (SII)** de **cualquier comuna de Chile** sobre imagen satelital en una aplicación nativa ultrarrápida para Windows.

> **Privacidad garantizada:** este repositorio solo contiene el código fuente. Tus ediciones, archivos de Catastro SII, KML y descargas quedan siempre en tu equipo (o en `%LOCALAPPDATA%\VisorRoles`) y están excluidos por `.gitignore`.

---

## Puesta en marcha en menos de 2 minutos (Windows)

**No necesitas instalar Python, Rust ni usar la consola.**

1. **Descarga** el instalador **`VisorRoles-Setup-v3.0.0.exe`** (o el `.zip` portable) desde la sección **[Releases](../../releases)**.
2. **Ábrelo**: aparecerá la pantalla inicial de **Configuración (`Datos y Comunas`)**.
3. **Elige tus regiones, comunas o Todo Chile**, haz clic en **`Descargar, Procesar y Abrir Mapa`** ¡y listo!

---

## ¿Qué datos son automáticos y cuáles requieren ClaveÚnica?

| Fuente de datos | Cobertura | ¿Requiere iniciar sesión? | Cómo se carga |
|---|---|---|---|
| **Cartografía Digital SII** (polígonos, roles, dirección, destino, avalúo) | **Todo Chile** (16 regiones, 347 comunas SII) | **No** (automático) | Selecciona tus comunas en la app |
| **Radio Urbano, PRC y Áreas de Riesgo** (MINVU) | **Todo Chile** | **No** (automático) | Activar casilla MINVU |
| **Catastro Frutícola por ROL** (CIREN) | **14 regiones** (Arica a Aysén) | **No** (automático) | Activar casilla CIREN |
| **Uso de la Tierra y Humedales** (CONAF / MMA) | **14 regiones + Humedales Urbanos nacional** | **No** (automático) | Activar casilla CONAF/MMA |
| **Remates por contribuciones** (TGR) | **Todo Chile** | **No** | Botón *Importar CSV/JSON* desde `remates.tgr.cl` |
| **Detalle Catastral e Historial (2018–2026)** (construcciones, suelos, contribuciones) | **Todo Chile** | **Sí (ClaveÚnica / RUT SII)** | Ver guía de 3 pasos abajo |

### Guía rápida: cómo descargar el Detalle Catastral SII (ClaveÚnica)

1. Dentro de la app, abre **`⚙ Datos y Comunas`** y haz clic en **`🔑 Ir al Portal SII (ClaveÚnica) ↗`** (o entra directamente a `https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO`).
2. Inicia sesión con tu **ClaveÚnica** o **RUT + Clave Tributaria** y descarga los semestres que necesites:
   - **`BRORGA2441_NAC_AAAA_S.zip`** → Detalle Catastral (Serie Agrícola y No Agrícola: construcciones, suelos, bien común, rol padre).
   - **`BRTMPNACROL_NAC_AAAA_S.gz`** → Rol de Cobro (opcional: cuotas trimestrales, exenciones, aseo).
3. **Arrastra** esos archivos sobre la ventana de **`Datos y Comunas`** (o usa *Seleccionar ZIP / GZ...*) y haz clic en **`Solo procesar Catastro`**.

---

## Novedades principales de V3

- **Subcarpetas por Región** (orden Norte → Sur) con casilla maestra por región y buscador instantáneo.
- **Ficha del Rol en la esquina superior derecha**: al hacer clic en un predio aparece despejada sin tapar el mapa.
- **Apilamiento en vivo al Fusionar (`G`)**: la ventana de fusiones queda arriba y justo debajo se van sumando **Avalúo Total**, **Superficie Total** y el **desglose proporcional por Destino SII** a medida que agregas predios.
- **Mapa limpio (`V`)**: oculta o muestra temporalmente todos los polígonos y capas dejando solo el mapa satelital, sin perder tus filtros.
- **Exportación filtrada**: menú **`📤 Exportar`** en la barra superior para exportar **únicamente los predios visibles con tus filtros actuales** a **Excel (`.xlsx` con hoja de Resumen)**, **KMZ** o **KML**.

---

## Atajos de teclado

| Atajo | Acción |
|---|---|
| `1 clic` | Ver ficha del predio (arriba a la derecha, sin zoom) |
| `V` | **Mapa limpio** (ocultar/mostrar todos los polígonos) |
| `G` | Activar/desactivar **Modo Fusión** (apilamiento en vivo) |
| `D` | Abrir/cerrar **Detalle Catastral e Historial (2018–2026)** |
| `C` / `F` | Centrar predio seleccionado / Ver todos los visibles |
| `E` | Editar vértices del polígono seleccionado |
| `M` | Regla de medición (distancia y área) |
| `K` | Calculadora rápida (con valores del predio) |
| `H` | Mostrar u ocultar panel lateral izquierdo |
| `Ctrl + Z` | Deshacer última edición |
| `Esc` | Cerrar ventana activa / cancelar herramienta |

---

## Para desarrolladores (compilar desde código fuente)

- **Arquitectura de binarios:** ver [docs/arquitectura-binarios.md](docs/arquitectura-binarios.md).
- **Tests Python:** `python -m unittest discover -s tests -v` (paquete en `src/visor_roles_etl/`, sin dependencias obligatorias).
- **CLI Python opcional:** `pip install -e .` → `visor-roles list-comunas` / `visor-roles export --output salida.xlsx`.
- **Compilar app Rust + empaquetar Windows:** `powershell -ExecutionPolicy Bypass -File tools/build_release_win.ps1`.
- **Respaldo privado personal:** `python scripts/respaldar_datos_privados.py` (sincroniza `cambios_usuario.txt` con merge 3 vías en tu repo privado).
