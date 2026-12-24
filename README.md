# Visor de Roles Prediales — SII Chile (V3 Nacional · 100% Rust)

Visor cartográfico nativo de alto rendimiento para **todo Chile** (16 regiones, 347 comunas SII), compilado como un único ejecutable `.exe` de Windows sin necesidad de instalar Python ni usar consola.

## Instalación y uso rápido (< 2 min)

1. Descarga **`VisorRoles-v3.0.0-win64-portable.zip`** (o el instalador desde GitHub Releases).
2. Descomprime y abre **`Visor de Roles.exe`**.
3. Si es tu primera vez, se abre automáticamente **`⚙ Datos y Comunas`**:
   - **Cuadro superior (`Por descargar`):** elige las regiones, comunas o **Todo Chile**.
   - **Cuadro inferior (`Ya descargadas en el mapa`):** muestra lo que ya está cargado (cada comuna descargada pasa automáticamente aquí).
   - **Detalle Catastral SII (opcional, con ClaveÚnica):** haz clic en el botón del portal `sismunInternet6`, descarga `BRORGA2441_NAC_AAAA_S.zip` y/o `BRTMPNACROL_NAC_AAAA_S.gz` y arrástralos a la ventana.
   - **Capas públicas de Entorno (opcionales):** MINVU (Radio Urbano, PRC, Riesgo), CIREN (Catastro Frutícola con el **último año disponible por región**: 2025 en V/RM, 2024 en III–X, 2022 en XV/I/XI), CONAF/MMA (Humedales y Uso de la Tierra) y Remates TGR.
4. Presiona **`🚀 Descargar y Cargar`**.

## Caché incremental y rendimiento

- **Caché local automático (`data/cache_etl/`):**
  - **Cartografía SII:** `.zip` reutilizados por 30 días + caché binario compacto `.rc2` por comuna (`sii_parsed/`).
  - **Catastro SII:** cada archivo nacional se particiona **una sola vez** en 16 recortes regionales `.gz` (`catastro_slices/`) y luego se ensambla en streaming por lotes regionales con RAM acotada (tolerante a UTF-8 `º` y Latin-1 `Ñ`).
  - **Entorno nacional:** caché HTTP de 30 días (`entorno_http/`) y cruce espacial paralelo multi-hilo.
- **Arranque instantáneo:** el visor abre de inmediato en paralelo y construye los índices de filtros/paños hermanos de Catastro en segundo plano.
- **Protección contra fallos:** liberación automática de handles en Windows antes de actualizar `catastro.bin` y `catch_unwind` en el hilo ETL.

## Funcionalidades principales

- **Cobertura nacional:** 16 regiones, 347 comunas SII, proyecciones UTM `19S`, `18S`, `17S`, `12S` + `WGS84`/`Web Mercator`, BVH multi-escala Hilbert sin colisiones para >64 comunas.
- **Ficha del Rol redimensionable (`RIGHT_TOP`):** alta y ajustable sin crecimiento progresivo, con edición en vivo, carpetas con recuento de roles únicos, links, comentarios y botón **`📍 Google Maps ↗`** directo a las coordenadas.
- **Fusiones y acumulado en vivo (`G` / `Shift+Clic`):** tarjeta de fusión arriba y suma en vivo de avalúo, superficie y desglose por destino SII debajo (sin duplicar roles multipolígono).
- **Mapa limpio (`V`):** oculta/muestra temporalmente todos los polígonos y capas sin borrar tus filtros.
- **Exportación filtrada:** Excel (`.xlsx` con hoja de detalle y hoja de resumen), `.kmz` y `.kml` respetando estrictamente los filtros activos.

## Modo CLI (opcional, para automatización)

```powershell
# Reconstruir una región completa en Rust puro (con caché incremental)
visor_roles.exe --etl-region VII

# Opciones adicionales: --force, --no-catastro, --no-entorno
```

## Compilar desde código fuente (desarrolladores)

```powershell
cd visor_roles
cargo test
cd ..
powershell -ExecutionPolicy Bypass -File tools/build_release_win.ps1
```

## Scripts auxiliares conservados

- `scripts/respaldar_datos_privados.py`: respaldo privado 3-way de `cambios_usuario.txt`.
- `scripts/descargar_remates_tgr.py`: descarga opcional de remates desde `remates.tgr.cl`.
- `tools/generate_icon.py`: generador del ícono `visor_roles.ico`.

## Licencia

MIT — ver [LICENSE](LICENSE).
