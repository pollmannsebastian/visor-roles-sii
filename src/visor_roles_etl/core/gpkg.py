"""Lector seguro de GeoPackage (SQLite + WKB Polygon/MultiPolygon) sin dependencias externas."""

from __future__ import annotations

import sqlite3
import struct
from pathlib import Path

_GPKG_ENV_SIZES = {0: 0, 1: 32, 2: 48, 3: 48, 4: 64}


def quote_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def normalizar_id(valor: object) -> str:
    if valor is None:
        return ""
    try:
        return str(int(float(str(valor).strip())))
    except ValueError:
        return str(valor).strip()


def get_feature_table(conn: sqlite3.Connection) -> tuple[str, int]:
    row = conn.execute(
        "SELECT table_name, srs_id FROM gpkg_contents WHERE data_type = 'features' LIMIT 1"
    ).fetchone()
    if not row:
        raise ValueError("No se encontró ninguna tabla de features en el GeoPackage.")
    return str(row[0]), int(row[1])


def parse_gpkg_polygons(blob: bytes) -> list[list[list[tuple[float, float]]]]:
    if len(blob) < 8 or blob[:2] != b"GP":
        raise ValueError("Geometría GeoPackage inválida (encabezado GP ausente).")
    flags = blob[3]
    if (flags >> 4) & 0x01:
        return []
    env_ind = (flags >> 1) & 0x07
    offset = 8 + _GPKG_ENV_SIZES[env_ind]

    def read_poly(buf: bytes, pos: int) -> tuple[list[list[tuple[float, float]]], int]:
        bo = "<" if buf[pos] == 1 else ">"
        pos += 1
        gtype = struct.unpack_from(bo + "I", buf, pos)[0]
        pos += 4
        if gtype != 3:
            raise ValueError(f"Tipo de subgeometría no soportado: {gtype}")
        n_rings = struct.unpack_from(bo + "I", buf, pos)[0]
        pos += 4
        rings: list[list[tuple[float, float]]] = []
        for _ in range(n_rings):
            n_pts = struct.unpack_from(bo + "I", buf, pos)[0]
            pos += 4
            vals = struct.unpack_from(f"{bo}{n_pts * 2}d", buf, pos)
            pos += n_pts * 16
            rings.append([(vals[i], vals[i + 1]) for i in range(0, len(vals), 2)])
        return rings, pos

    bo = "<" if blob[offset] == 1 else ">"
    gtype = struct.unpack_from(bo + "I", blob, offset + 1)[0]
    if gtype == 3:
        rings, _ = read_poly(blob, offset)
        return [rings]
    if gtype == 6:
        n_polys = struct.unpack_from(bo + "I", blob, offset + 5)[0]
        pos = offset + 9
        polys: list[list[list[tuple[float, float]]]] = []
        for _ in range(n_polys):
            rings, pos = read_poly(blob, pos)
            polys.append(rings)
        return polys
    raise ValueError(f"Tipo de geometría WKB no soportado: {gtype}")


def load_points_attributes(gpkg_path: Path) -> dict[tuple[str, str, str], tuple[str, int, str]]:
    """Retorna `(COMUNA, MANZANA, PREDIO) -> (direccion, avaluo_int, bien_comun)`."""
    out: dict[tuple[str, str, str], tuple[str, int, str]] = {}
    conn = sqlite3.connect(str(gpkg_path))
    try:
        table, _ = get_feature_table(conn)
        sql = f"""
            SELECT COMUNA, MANZANA, PREDIO, DIRECCION_PREDIAL, AVALUO_TOTAL,
                   COMUNA_BC, MANZANA_BC, PREDIO_BC
            FROM {quote_ident(table)}
        """
        for comuna, manzana, predio, direccion, avaluo, com_bc, manz_bc, pred_bc in conn.execute(sql):
            key = (normalizar_id(comuna), normalizar_id(manzana), normalizar_id(predio))
            if key in out:
                continue
            dir_txt = str(direccion or "").strip()
            try:
                av_int = int(float(str(avaluo))) if avaluo not in (None, "") else 0
            except ValueError:
                av_int = 0
            bc_txt = (
                f"{normalizar_id(com_bc)}-{normalizar_id(manz_bc)}-{normalizar_id(pred_bc)}"
                if com_bc and manz_bc and pred_bc
                else ""
            )
            out[key] = (dir_txt, max(av_int, 0), bc_txt)
    finally:
        conn.close()
    return out

