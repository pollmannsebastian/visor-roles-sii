"""
Exporta todos los polígonos (*_POLIGONOS.gpkg) y metadatos (*_PUNTOS.gpkg) desde
los archivos .zip hacia un único archivo binario ultracompacto (visor_roles/data/roles.bin)
para que el visor nativo en Rust lo cargue en milisegundos con mínima memoria RAM.

Optimizaciones:
  - Cero librerías externas (solo biblioteca estándar de Python).
  - Usa array('d') / array('f') contiguos en C y struct.Struct precompilados
    para escalar con baja RAM incluso con las 346 comunas de Chile.
  - Deduplicación de strings UTF-8 en arena contigua.
  - Descarta vértices de cierre repetidos.
"""

from __future__ import annotations

import argparse
import math
import sqlite3
import struct
import sys
import tempfile
import zipfile
from array import array
from pathlib import Path

from generar_kmz_poligonos import (
    area_anillo_m2,
    normalizar_id,
    obtener_info_tabla,
    parsear_gpkg_poligonos,
    utm19s_a_wgs84,
)

PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_INPUT_DIR = PROJECT_ROOT / "data" / "sii_zips"
DEFAULT_OUTPUT_FILE = PROJECT_ROOT / "visor_roles" / "data" / "roles.bin"
_MERCATOR_R = 6378137.0

# Packers precompilados para máximo rendimiento en exportación masiva
_HDR_PART1 = struct.Struct("<8sIIIIIII")
_HDR_PART2 = struct.Struct("<dd12x")
_COM_STRUCT = struct.Struct("<III")
_PROP_STRUCT = struct.Struct("<fffffHHIIIIIIIIQHHI")
_PAIR_STRUCT = struct.Struct("<II")


def lonlat_a_mercator(lon_deg: float, lat_deg: float) -> tuple[float, float]:
    """Proyecta (lon, lat) WGS 84 a metros Web Mercator (EPSG:3857)."""
    lat_c = max(min(lat_deg, 85.05112878), -85.05112878)
    mx = _MERCATOR_R * math.radians(lon_deg)
    my = _MERCATOR_R * math.log(math.tan(math.pi * 0.25 + math.radians(lat_c) * 0.5))
    return mx, my


class ArenaStrings:
    """Arena UTF-8 con deduplicación para minimizar tamaño en disco y RAM."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._map: dict[str, tuple[int, int]] = {}

    def add(self, texto: str) -> tuple[int, int]:
        if not texto:
            return 0, 0
        hit = self._map.get(texto)
        if hit is not None:
            return hit
        encoded = texto.encode("utf-8")
        off = len(self._buf)
        ln = len(encoded)
        self._buf.extend(encoded)
        val = (off, ln)
        self._map[texto] = val
        return val

    def bytes(self) -> bytes:
        return bytes(self._buf)


def cargar_puntos_raw(ruta_gpkg: Path) -> dict[tuple[str, str, str], tuple[str, int, str]]:
    """Retorna (COMUNA, MANZANA, PREDIO) -> (direccion, avaluo_int, bien_comun)."""
    mapa: dict[tuple[str, str, str], tuple[str, int, str]] = {}
    conn = sqlite3.connect(str(ruta_gpkg))
    try:
        tabla, _ = obtener_info_tabla(conn)
        consulta = f"""
            SELECT COMUNA, MANZANA, PREDIO, DIRECCION_PREDIAL, AVALUO_TOTAL,
                   COMUNA_BC, MANZANA_BC, PREDIO_BC
            FROM "{tabla}"
        """
        for comuna, manzana, predio, direccion, avaluo, com_bc, manz_bc, pred_bc in conn.execute(consulta):
            clave = (normalizar_id(comuna), normalizar_id(manzana), normalizar_id(predio))
            if clave in mapa:
                continue
            dir_txt = str(direccion or "").strip()
            try:
                av_int = int(float(str(avaluo))) if avaluo not in (None, "") else 0
            except ValueError:
                av_int = 0
            if com_bc and manz_bc and pred_bc:
                bc_txt = f"{normalizar_id(com_bc)}-{normalizar_id(manz_bc)}-{normalizar_id(pred_bc)}"
            else:
                bc_txt = ""
            mapa[clave] = (dir_txt, max(av_int, 0), bc_txt)
    finally:
        conn.close()
    return mapa


def descubrir_zips(carpeta_zips: Path, filtro_comunas: set[str] | None) -> list[Path]:
    zips = sorted(carpeta_zips.glob("*.zip"))
    if not zips and carpeta_zips == DEFAULT_INPUT_DIR:
        # Respaldo: buscar también en la raíz si el usuario dejó ZIPs ahí
        zips = sorted(PROJECT_ROOT.glob("*.zip"))
    if filtro_comunas:
        zips = [z for z in zips if any(tok in z.stem.upper() for tok in filtro_comunas)]
    return zips


def exportar(
    carpeta_zips: Path,
    archivo_salida: Path,
    filtro_comunas: set[str] | None = None,
) -> None:
    src_dir = Path(__file__).resolve().parent.parent / "src"
    if str(src_dir) not in sys.path:
        sys.path.insert(0, str(src_dir))
    from visor_roles_etl.pipelines.sii_cartografia import export_roles_bin

    export_roles_bin(carpeta_zips, archivo_salida, filtro_comunas=filtro_comunas)
    return
    if not zips:
        raise FileNotFoundError(
            f"No se encontraron archivos .zip en: {carpeta_zips}\n"
            "Tip: ejecuta primero 'python scripts/descargar_sii.py'."
        )

    arena = ArenaStrings()
    comunas: list[tuple[int, int, int]] = []

    # Arrays contiguos en C: ~4x menos RAM que listas de float en Python
    verts_abs_x = array("d")
    verts_abs_y = array("d")
    polys_buf = bytearray()
    rings_buf = bytearray()
    num_polys = 0
    num_rings = 0
    props_raw: list[tuple] = []

    min_gx = float("inf")
    max_gx = float("-inf")
    min_gy = float("inf")
    max_gy = float("-inf")

    with tempfile.TemporaryDirectory() as tmpdir:
        tmp_path = Path(tmpdir)

        for ruta_zip in zips:
            print(f"Procesando {ruta_zip.name}...")
            with zipfile.ZipFile(ruta_zip, "r") as zf:
                nombres = zf.namelist()
                archivos_poli = [n for n in nombres if n.upper().endswith("_POLIGONOS.GPKG")]
                archivos_puntos = [n for n in nombres if n.upper().endswith("_PUNTOS.GPKG")]
                if not archivos_poli:
                    print(f"  (Sin *_POLIGONOS.gpkg en {ruta_zip.name}, se omite)")
                    continue

                atributos: dict[tuple[str, str, str], tuple[str, int, str]] = {}
                for np in archivos_puntos:
                    ruta_pt = Path(zf.extract(np, tmp_path))
                    atributos.update(cargar_puntos_raw(ruta_pt))

                for nombre_gpkg in archivos_poli:
                    ruta_gpkg = Path(zf.extract(nombre_gpkg, tmp_path))
                    conn = sqlite3.connect(str(ruta_gpkg))
                    try:
                        tabla, srs_id = obtener_info_tabla(conn)
                        if srs_id not in (32719, 4326):
                            raise ValueError(f"CRS no soportado en {nombre_gpkg}: EPSG:{srs_id}")
                        filas = conn.execute(
                            f"""
                            SELECT NOM_COMUNA, COMUNA, MANZANA, PREDIO,
                                   CODIGO_DESTINO, SEMESTRE, AGNO, geom
                            FROM "{tabla}"
                            WHERE geom IS NOT NULL
                            ORDER BY CAST(MANZANA AS INTEGER), CAST(PREDIO AS INTEGER)
                            """
                        ).fetchall()
                    finally:
                        conn.close()

                    if not filas:
                        continue

                    nom_comuna = str(filas[0][0] or Path(nombre_gpkg).stem).strip()
                    com_code_str = normalizar_id(filas[0][1])
                    com_code_int = int(com_code_str) if com_code_str.isdigit() else 0
                    c_off, c_len = arena.add(nom_comuna)
                    comuna_idx = len(comunas)
                    comunas.append((c_off, c_len, com_code_int))

                    cnt = 0
                    for _nom, comuna, manzana, predio, destino, semestre, agno, blob in filas:
                        geoms = parsear_gpkg_poligonos(blob)
                        if not geoms:
                            continue

                        poly_start = num_polys
                        poly_count = 0
                        area_total = 0.0
                        p_min_x = float("inf")
                        p_max_x = float("-inf")
                        p_min_y = float("inf")
                        p_max_y = float("-inf")

                        for anillos in geoms:
                            if not anillos or len(anillos[0]) < 3:
                                continue
                            area_total += area_anillo_m2(anillos[0])
                            for hueco in anillos[1:]:
                                area_total -= area_anillo_m2(hueco)

                            ring_start = num_rings
                            ring_count = 0
                            for anillo in anillos:
                                pts = anillo[:-1] if len(anillo) > 1 and anillo[0] == anillo[-1] else anillo
                                if len(pts) < 3:
                                    continue
                                v_start = len(verts_abs_x)
                                for x, y in pts:
                                    lon, lat = utm19s_a_wgs84(x, y) if srs_id == 32719 else (x, y)
                                    mx, my = lonlat_a_mercator(lon, lat)
                                    verts_abs_x.append(mx)
                                    verts_abs_y.append(my)
                                    if mx < p_min_x:
                                        p_min_x = mx
                                    if mx > p_max_x:
                                        p_max_x = mx
                                    if my < p_min_y:
                                        p_min_y = my
                                    if my > p_max_y:
                                        p_max_y = my
                                rings_buf.extend(_PAIR_STRUCT.pack(v_start, len(pts)))
                                num_rings += 1
                                ring_count += 1

                            if ring_count > 0:
                                polys_buf.extend(_PAIR_STRUCT.pack(ring_start, ring_count))
                                num_polys += 1
                                poly_count += 1

                        if poly_count == 0:
                            continue

                        if p_min_x < min_gx:
                            min_gx = p_min_x
                        if p_max_x > max_gx:
                            max_gx = p_max_x
                        if p_min_y < min_gy:
                            min_gy = p_min_y
                        if p_max_y > max_gy:
                            max_gy = p_max_y

                        com_n = normalizar_id(comuna)
                        manz_n = normalizar_id(manzana)
                        pred_n = normalizar_id(predio)
                        manz_i = int(manz_n) if manz_n.isdigit() else 0
                        pred_i = int(pred_n) if pred_n.isdigit() else 0
                        dest_str = str(destino or "").strip()
                        dest_u16 = ord(dest_str[0]) if dest_str else 0
                        sem_i = int(normalizar_id(semestre)) if semestre is not None else 0
                        agno_i = int(normalizar_id(agno)) if agno is not None else 0

                        dir_txt, avaluo_i, bc_txt = atributos.get((com_n, manz_n, pred_n), ("", 0, ""))
                        d_off, d_len = arena.add(dir_txt)
                        bc_off, bc_len = arena.add(bc_txt)

                        props_raw.append(
                            (
                                p_min_x,
                                p_min_y,
                                p_max_x,
                                p_max_y,
                                max(area_total, 0.0),
                                comuna_idx,
                                dest_u16,
                                manz_i,
                                pred_i,
                                poly_start,
                                poly_count,
                                d_off,
                                d_len,
                                bc_off,
                                bc_len,
                                avaluo_i,
                                sem_i,
                                agno_i,
                            )
                        )
                        cnt += 1

                    print(f"  -> {nom_comuna}: {cnt:,} polígonos".replace(",", "."))

    if not props_raw:
        raise RuntimeError("No se encontraron polígonos válidos en los archivos ZIP.")

    origin_mx = 0.5 * (min_gx + max_gx)
    origin_my = 0.5 * (min_gy + max_gy)
    str_bytes = arena.bytes()
    num_verts = len(verts_abs_x)

    archivo_salida.parent.mkdir(parents=True, exist_ok=True)
    with open(archivo_salida, "wb") as f:
        f.write(
            _HDR_PART1.pack(
                b"ROLESBN1",
                1,
                len(comunas),
                len(props_raw),
                num_polys,
                num_rings,
                num_verts,
                len(str_bytes),
            )
        )
        f.write(_HDR_PART2.pack(origin_mx, origin_my))
        assert f.tell() == 64

        for c_off, c_len, c_code in comunas:
            f.write(_COM_STRUCT.pack(c_off, c_len, c_code))

        props_buf = bytearray(len(props_raw) * 72)
        for i, p in enumerate(props_raw):
            _PROP_STRUCT.pack_into(
                props_buf,
                i * 72,
                p[0] - origin_mx,
                p[1] - origin_my,
                p[2] - origin_mx,
                p[3] - origin_my,
                p[4],
                p[5],
                p[6],
                p[7],
                p[8],
                p[9],
                p[10],
                p[11],
                p[12],
                p[13],
                p[14],
                p[15],
                p[16],
                p[17],
                0,
            )
        f.write(props_buf)
        f.write(polys_buf)
        f.write(rings_buf)

        # Escritura de vértices relativos usando array('f') en bloques
        chunk = 65536
        for i in range(0, num_verts, chunk):
            end = min(i + chunk, num_verts)
            out_f = array("f")
            for j in range(i, end):
                out_f.append(verts_abs_x[j] - origin_mx)
                out_f.append(verts_abs_y[j] - origin_my)
            if sys.byteorder != "little":
                out_f.byteswap()
            out_f.tofile(f)

        f.write(str_bytes)

    size_mb = archivo_salida.stat().st_size / (1024 * 1024)
    print(f"\nBinario generado: {archivo_salida}")
    print(f"  Comunas:     {len(comunas)}")
    print(f"  Propiedades: {len(props_raw):,}".replace(",", "."))
    print(f"  Polígonos:   {num_polys:,}".replace(",", "."))
    print(f"  Anillos:     {num_rings:,}".replace(",", "."))
    print(f"  Vértices:    {num_verts:,}".replace(",", "."))
    print(f"  Strings:     {len(str_bytes) / 1024:.1f} KB")
    print(f"  Tamaño total:{size_mb:.2f} MB")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Convierte ZIPs de cartografía digital SII a visor_roles/data/roles.bin."
    )
    parser.add_argument(
        "--input",
        type=Path,
        default=DEFAULT_INPUT_DIR,
        help=f"Carpeta con archivos .zip del SII (por defecto: {DEFAULT_INPUT_DIR}).",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=DEFAULT_OUTPUT_FILE,
        help=f"Ruta de salida roles.bin (por defecto: {DEFAULT_OUTPUT_FILE}).",
    )
    parser.add_argument(
        "--comunas",
        nargs="+",
        help="Filtrar solo ZIPs cuyo nombre contenga estos textos (ej: LINARES COLBUN).",
    )
    args = parser.parse_args()
    filtro = {c.strip().upper() for c in args.comunas} if args.comunas else None
    exportar(args.input, args.output, filtro)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
