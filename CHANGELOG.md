# Changelog

## [3.0.0] — 2026-12-24
### Agregado
- **Ejecutable Windows 100% auto-contenido (`Visor de Roles.exe`)**: ya no requiere instalar Python, Rust ni usar terminal para descargar comunas o procesar datos.
- **Ventana Inicial / Gestor de Datos (`⚙ Datos y Comunas`)**: selector de las 16 regiones y 347 comunas de Chile (o Todo Chile), barra de progreso en vivo, recarga en caliente y guía paso a paso de descarga de **Detalle Catastral SII con ClaveÚnica** (botón directo al portal + arrastrar y soltar `.zip`/`.gz`).
- **Cobertura Todo Chile**:
  - Proyecciones UTM completas (`EPSG:32719`, `32718`, `32717`, `32712`, `24878`, `24879`, `4326`, `3857`).
  - Catálogo oficial de 16 regiones y 347 comunas del SII (`chile.rs` y `chile.py`).
  - **Subcarpetas por Región** en el filtro de Comunas con checkbox maestro por región y buscador rápido.
  - Descubrimiento dinámico multi-región para MINVU (Límites Urbanos + PRC/Riesgo), CIREN (Catastro Frutícola en 14 regiones), CONAF (Uso de la Tierra y Humedales en 14 regiones) y MMA (Humedales Urbanos).
- **Nuevo Inspector Superior Derecho (`RIGHT_TOP`) y Fusión Apilada en vivo**: al hacer clic en un rol aparece su ficha en la zona superior derecha; al activar Fusión (`G`), la ventanita de fusiones queda arriba y debajo se apilan en vivo los Avalúos, Superficie y desglose por Destino SII (deduplicando roles con múltiples polígonos).
- **Toggle "Mapa limpio" (`V`)**: oculta temporalmente todos los polígonos y capas vectoriales dejando solo el mapa base limpio sin borrar filtros.
- **Exportación filtrada nativa a Excel (`.xlsx`), KMZ y KML**: exporta exactamente los predios que cumplen los filtros activos (Excel con 2 hojas: `Predios Filtrados` + `Resumen`).
- **Estructura Python V3 (`pyproject.toml`, `src/visor_roles_etl/`, `tests/`)**, instalador Inno Setup (`tools/installer.iss`) y CI/CD en GitHub Actions.

### Corregido
- Eliminadas todas las carpetas personales del autor del código público.
- Corregido colapso de BVH para datasets con > 64 comunas activas (`comuna_fold_collision`).
- Corregido descarte silencioso de polígonos gigantes en `build_poly_grid`.
- Corregido soporte `<MultiGeometry>` en cruce KML y ordenamiento numérico de ROL en `cambios_usuario.txt`.
- Protección contra clic/scroll fantasma sobre paneles flotantes.

## [2.0.0] — 2026-12-23
- Etiquetado en `v2.0.0` (rama `release/v2`): entorno V2 (MINVU, CIREN, CONAF, MMA, TGR), paños hermanos, historial de portapapeles, regla arrastrable y merge 3 vías.

## [1.0.0]
- Etiquetado en `v1.0`: visor nativo Rust base + Detalle Catastral SII 2018–2026.

