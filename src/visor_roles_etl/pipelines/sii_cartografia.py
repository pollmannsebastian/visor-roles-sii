"""Pipeline cartográfico SII nacional: descarga incremental + build `roles.bin` con caché y UTM completo."""

from __future__ import annotations

import hashlib
import json
import sqlite3
import sys
import tempfile
import zipfile
from array import array
from pathlib import Path

from visor_roles_etl.core.arena import ArenaStrings
from visor_roles_etl.core.formats import ROLES_COMUNA, ROLES_HDR_1, ROLES_HDR_2, ROLES_PAIR, ROLES_PROP
from visor_roles_etl.core.geo import area_anillo_m2, lonlat_a_mercator, srs_a_wgs84
from visor_roles_etl.core.gpkg import (
    get_feature_table,
    load_points_attributes,
    normalizar_id,
    parse_gpkg_polygons,
    quote_ident,
)

SUPPORTED_SRS = {4326, 3857, 32719, 32718, 32717, 32712, 24879, 24878}


def _zips_signature(zips: list[Path]) -> str:
    h = hashlib.blake2b(digest_size=16)
    for z in sorted(zips):
        st = z.stat()
        h.update(f"{z.name}|{st.st_size}|{st.st_mtime_ns}\n".encode("utf-8"))
    return h.hexdigest()


def export_roles_bin(
    zips_dir: Path,
    output_file: Path,
    filtro_comunas: set[str] | None = None,
    *,
    force: bool = False,
) -> bool:
    """Construye `roles.bin` (`ROLESBN1`) soportando todos los husos UTM de Chile.

    Retorna `True` si regeneró el archivo, `False` si el caché incremental ya estaba al día.
    """
    zips = sorted(zips_dir.glob("*.zip"))
    if filtro_comunas:
        zips = [z for z in zips if any(tok in z.stem.upper() for tok in filtro_comunas)]
    if not zips:
        raise FileNotFoundError(f"No se encontraron archivos .zip en: {zips_dir}")

    sig = _zips_signature(zips)
    manifest_p = output_file.parent / ".roles_manifest.json"
    if not force and output_file.exists() and manifest_p.exists():
        try:
            meta = json.loads(manifest_p.read_text(encoding="utf-8"))
            if meta.get("sig") == sig and meta.get("size") == output_file.stat().st_size:
                print(f"roles.bin al día (caché exacto): {output_file}")
                return False
        except (OSError, ValueError):
            pass

    arena = ArenaStrings()
    comunas: list[tuple[int, int, int]] = []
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
                    atributos.update(load_points_attributes(Path(zf.extract(np, tmp_path))))

                for nombre_gpkg in archivos_poli:
                    ruta_gpkg = Path(zf.extract(nombre_gpkg, tmp_path))
                    conn = sqlite3.connect(str(ruta_gpkg))
                    try:
                        tabla, srs_id = get_feature_table(conn)
                        if srs_id not in SUPPORTED_SRS:
                            raise ValueError(f"CRS no soportado en {nombre_gpkg}: EPSG:{srs_id}")
                        filas = conn.execute(
                            f"""
                            SELECT NOM_COMUNA, COMUNA, MANZANA, PREDIO,
                                   CODIGO_DESTINO, SEMESTRE, AGNO, geom
                            FROM {quote_ident(tabla)}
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
                        geoms = parse_gpkg_polygons(blob)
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
                                    lon, lat = srs_a_wgs84(x, y, srs_id)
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
                                rings_buf.extend(ROLES_PAIR.pack(v_start, len(pts)))
                                num_rings += 1
                                ring_count += 1

                            if ring_count > 0:
                                polys_buf.extend(ROLES_PAIR.pack(ring_start, ring_count))
                                num_polys += 1
                                poly_count += 1

                        if poly_count == 0:
                            continue

                        min_gx = min(min_gx, p_min_x)
                        max_gx = max(max_gx, p_max_x)
                        min_gy = min(min_gy, p_min_y)
                        max_gy = max(max_gy, p_max_y)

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
                                p_min_x, p_min_y, p_max_x, p_max_y, max(area_total, 0.0),
                                comuna_idx, dest_u16, manz_i, pred_i, poly_start, poly_count,
                                d_off, d_len, bc_off, bc_len, avaluo_i, sem_i, agno_i,
                            )
                        )
                        cnt += 1
                    print(f"  -> {nom_comuna}: {cnt:,} polígonos (EPSG:{srs_id})".replace(",", "."))

    if not props_raw:
        raise RuntimeError("No se encontraron polígonos válidos en los archivos ZIP.")

    origin_mx = 0.5 * (min_gx + max_gx)
    origin_my = 0.5 * (min_gy + max_gy)
    str_bytes = arena.raw()
    num_verts = len(verts_abs_x)

    output_file.parent.mkdir(parents=True, exist_ok=True)
    tmp_out = output_file.with_suffix(".bin.tmp")
    with open(tmp_out, "wb") as f:
        f.write(
            ROLES_HDR_1.pack(
                b"ROLESBN1", 1, len(comunas), len(props_raw), num_polys, num_rings, num_verts, len(str_bytes)
            )
        )
        f.write(ROLES_HDR_2.pack(origin_mx, origin_my))
        for c_off, c_len, c_code in comunas:
            f.write(ROLES_COMUNA.pack(c_off, c_len, c_code))
        props_buf = bytearray(len(props_raw) * 72)
        for i, p in enumerate(props_raw):
            ROLES_PROP.pack_into(
                props_buf, i * 72,
                p[0] - origin_mx, p[1] - origin_my, p[2] - origin_mx, p[3] - origin_my,
                p[4], p[5], p[6], p[7], p[8], p[9], p[10], p[11], p[12], p[13], p[14],
                p[15], p[16], p[17], 0,
            )
        f.write(props_buf)
        f.write(polys_buf)
        f.write(rings_buf)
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
    tmp_out.replace(output_file)
    manifest_p.write_text(
        json.dumps({"sig": sig, "size": output_file.stat().st_size}, indent=2),
        encoding="utf-8",
    )
    print(f"roles.bin generado: {output_file} ({output_file.stat().st_size / (1024 * 1024):.2f} MB)")
    return True

