#!/usr/bin/env python3
"""
Descargador y procesador espacial V2 (Entorno de Oportunidades) — cero dependencias externas.

Lee las comunas activas y el origen Web Mercator desde `visor_roles/data/roles.bin`,
descarga ÚNICAMENTE los datos de esas comunas desde APIs públicas gratuitas (sin login):
  1. MINVU — Límites Urbanos (Radio Urbano real por comuna) + Zonificación PRC + Áreas de Riesgo
     (https://geoide.minvu.cl/server/rest/services/IPT/PRC_Maule/FeatureServer y Limites_Urbanos)
  2. CIREN — Catastro Frutícola 2024 (Región del Maule, cruce exacto por ROL + especies)
     (https://esri.ciren.cl/server/rest/services/IDEMINAGRI/CATASTRO_FRUTICOLA/MapServer/62)
  3. CONAF — Uso de la Tierra 2021 (Humedales, Bosque Nativo, Plantaciones, Terrenos Agrícolas)
     (https://esri.ciren.cl/server/rest/services/IDEMINAGRI/USO_DE_LA_TIERRA_CUT_CONAF/MapServer/16)
  4. MMA — Humedales Urbanos declarados (descarga nacional liviana 1,2 MB filtrada por comuna)
     (https://lineasdebasepublicas.mma.gob.cl/datos_abiertos/...)
  5. TGR — Remates por contribuciones impagas (importación opcional por ROL desde
     `data/entorno/remates_tgr.csv` o `.json` exportado de https://remates.tgr.cl/)

Genera:
  - Caché filtrado por comuna en `data/entorno/` (ignorado por Git)
  - Binario ultracompacto `visor_roles/data/entorno_v2.bin` (`ENV2BIN1`, ~4-8 MB)
"""

from __future__ import annotations

import argparse
import csv
import io
import json
import math
import re
import ssl
import struct
import sys
import time
import unicodedata
import urllib.parse
import urllib.request
import zipfile
from collections import Counter, defaultdict
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_ROLES_BIN = PROJECT_ROOT / "visor_roles" / "data" / "roles.bin"
DEFAULT_CACHE_DIR = PROJECT_ROOT / "data" / "entorno"
DEFAULT_OUTPUT_BIN = PROJECT_ROOT / "visor_roles" / "data" / "entorno_v2.bin"

MERCATOR_R = 6_378_137.0

# === URLs públicas verificadas ===
MINVU_PRC_MAULE_BASE = "https://geoide.minvu.cl/server/rest/services/IPT/PRC_Maule/FeatureServer"
MINVU_LU_NACIONAL = "https://geoide.minvu.cl/server/rest/services/IPT/Limites_Urbanos/FeatureServer/0"
CIREN_FRUTICOLA_MAULE = (
    "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/CATASTRO_FRUTICOLA/MapServer/62"
)
CONAF_USO_MAULE = (
    "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/USO_DE_LA_TIERRA_CUT_CONAF/MapServer/16"
)
MMA_HUM_URBANOS_ZIP = (
    "https://lineasdebasepublicas.mma.gob.cl/datos_abiertos/dataset/"
    "6f95dcf8-51fd-474c-b34e-79521e50a4cf/resource/"
    "cd03641d-ef56-4ab2-876e-4c19b1ebbcf1/download/humedales-urbanos_geojson.zip"
)

# === Flags por propiedad (ENV2BIN1) ===
ENV_IN_URBANO = 1 << 0
ENV_IN_PRC_RIESGO = 1 << 1
ENV_IN_HUMEDAL = 1 << 2
ENV_NEAR_HUMEDAL_200 = 1 << 3
ENV_HAS_FRUTAL = 1 << 4
ENV_HAS_BOSQUE_NATIVO = 1 << 5
ENV_EN_REMATE_TGR = 1 << 6
ENV_HAS_PLANTACION = 1 << 7
ENV_HAS_USO_AGRICOLA = 1 << 8
ENV_HAS_PRADERA_MAT = 1 << 9
ENV_HAS_AREA_URBANA_CONAF = 1 << 10

_HDR_STRUCT = struct.Struct("<8sIIIIIIIIIIIII4xQQQQQQQQQQQQdd")  # 176 bytes (v3 incluye origin_mx, origin_my)
_PROP_STRUCT = struct.Struct("<fIIHHHBB")                         # 20 bytes
_STR_REF = struct.Struct("<II")                                   # 8 bytes
_ZONE_STRUCT = struct.Struct("<IIIIIIII")                         # 32 bytes
_REMATE_STRUCT = struct.Struct("<IQIIIIIIIIIIII")                 # 60 bytes
_FRUT_TXT_STRUCT = struct.Struct("<III")                          # 12 bytes
_POLY_STRUCT = struct.Struct("<IIIIII")                           # 24 bytes
_RING_STRUCT = struct.Struct("<II")                               # 8 bytes
_VERT_STRUCT = struct.Struct("<ff")                               # 8 bytes

assert _HDR_STRUCT.size == 176
assert _PROP_STRUCT.size == 20
assert _ZONE_STRUCT.size == 32
assert _REMATE_STRUCT.size == 60
assert _FRUT_TXT_STRUCT.size == 12
assert _POLY_STRUCT.size == 24

_SSL_CTX = ssl.create_default_context()
_HEADERS = {"User-Agent": "Mozilla/5.0 (compatible; VisorRolesV2/2.0)"}


def norm_txt(s: str) -> str:
    s = unicodedata.normalize("NFKD", s or "")
    s = "".join(ch for ch in s if not unicodedata.combining(ch))
    return re.sub(r"\s+", " ", s.upper().strip())


def lonlat_to_merc(lon: float, lat: float) -> tuple[float, float]:
    mx = MERCATOR_R * math.radians(lon)
    lat_c = max(min(lat, 85.05112878), -85.05112878)
    my = MERCATOR_R * math.log(math.tan(math.pi / 4.0 + math.radians(lat_c) / 2.0))
    return mx, my


def merc_to_lonlat(mx: float, my: float) -> tuple[float, float]:
    lon = math.degrees(mx / MERCATOR_R)
    lat = math.degrees(2.0 * math.atan(math.exp(my / MERCATOR_R)) - math.pi / 2.0)
    return lon, lat


def http_get_bytes(url: str, timeout: int = 35, retries: int = 3) -> bytes:
    last_err = None
    for attempt in range(retries):
        try:
            req = urllib.request.Request(url, headers=_HEADERS)
            with urllib.request.urlopen(req, timeout=timeout, context=_SSL_CTX) as resp:
                return resp.read()
        except Exception as exc:
            last_err = exc
            if attempt + 1 < retries:
                time.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"Error descargando {url}: {last_err}")


def http_get_json(url: str, timeout: int = 35) -> dict:
    return json.loads(http_get_bytes(url, timeout=timeout).decode("utf-8", "replace"))


def query_arcgis_all(
    layer_url: str,
    where: str,
    out_fields: str,
    *,
    return_geometry: bool = True,
    out_sr: int = 4326,
    page_size: int = 1500,
    max_allowable_offset: float | None = None,
) -> list[dict]:
    features: list[dict] = []
    offset = 0
    while True:
        params: dict[str, str] = {
            "where": where,
            "outFields": out_fields,
            "returnGeometry": "true" if return_geometry else "false",
            "outSR": str(out_sr),
            "resultOffset": str(offset),
            "resultRecordCount": str(page_size),
            "f": "json",
        }
        if max_allowable_offset is not None and return_geometry:
            params["maxAllowableOffset"] = str(max_allowable_offset)
        url = f"{layer_url.rstrip('/')}/query?{urllib.parse.urlencode(params)}"
        data = http_get_json(url, timeout=45)
        if data.get("error"):
            raise RuntimeError(f"ArcGIS error en {layer_url}: {data['error']}")
        batch = data.get("features") or []
        features.extend(batch)
        if not data.get("exceededTransferLimit") and len(batch) < page_size:
            break
        if not batch:
            break
        offset += len(batch)
    return features


def expand_comuna_sql_variants(names: list[str]) -> str:
    variants: set[str] = set()
    accent_map = {
        "COLBUN": "COLBÚN",
        "LONGAVI": "LONGAVÍ",
        "CONSTITUCION": "CONSTITUCIÓN",
        "CURICO": "CURICÓ",
        "VICHUQUEN": "VICHUQUÉN",
        "CONCEPCION": "CONCEPCIÓN",
        "CHILLAN": "CHILLÁN",
        "ANGEL": "ÁNGEL",
    }
    for n in names:
        nu = norm_txt(n)
        variants.add(nu)
        variants.add(n.upper().strip())
        if nu in accent_map:
            variants.add(accent_map[nu])
    quoted = ",".join("'" + v.replace("'", "''") + "'" for v in sorted(variants))
    return f"({quoted})"


def load_roles_bin(roles_bin: Path) -> tuple[float, float, list[tuple[str, int]], list[tuple[int, int, int, float, float]]]:
    """Retorna (origin_mx, origin_my, comunas[(name, code)], props[(com_code, man, pred, cx, cy)])."""
    buf = roles_bin.read_bytes()
    if len(buf) < 64 or buf[:8] != b"ROLESBN1":
        raise RuntimeError(f"roles.bin inválido: {roles_bin}")
    _ver, n_com, n_props, n_polys, n_rings, n_verts, _slen = struct.unpack_from("<IIIIIII", buf, 8)
    origin_mx, origin_my = struct.unpack_from("<dd", buf, 36)
    str_off = 64 + n_com * 12 + n_props * 72 + n_polys * 8 + n_rings * 8 + n_verts * 8

    comunas: list[tuple[str, int]] = []
    off = 64
    for _ in range(n_com):
        no, nl, code = struct.unpack_from("<III", buf, off)
        name = buf[str_off + no : str_off + no + nl].decode("utf-8", "replace")
        comunas.append((name, code))
        off += 12

    ps = struct.Struct("<fffffHHIIIIIIIIQHHI")
    props: list[tuple[int, int, int, float, float]] = []
    for _ in range(n_props):
        v = ps.unpack_from(buf, off)
        cx = 0.5 * (v[0] + v[2])
        cy = 0.5 * (v[1] + v[3])
        com_code = comunas[v[5]][1]
        props.append((com_code, v[7], v[8], cx, cy))
        off += 72
    return origin_mx, origin_my, comunas, props


def rings_from_esri_geom(geom: dict | None, origin_mx: float, origin_my: float) -> list[list[tuple[float, float]]]:
    if not geom or "rings" not in geom:
        return []
    out = []
    for ring in geom["rings"]:
        if len(ring) < 3:
            continue
        pts = []
        for lon, lat in ring:
            mx, my = lonlat_to_merc(lon, lat)
            pts.append((mx - origin_mx, my - origin_my))
        if pts[0] == pts[-1] and len(pts) > 3:
            pts.pop()
        if len(pts) >= 3:
            out.append(pts)
    return out


def rings_from_geojson_geom(geom: dict | None, origin_mx: float, origin_my: float) -> list[list[tuple[float, float]]]:
    if not geom:
        return []
    gtype = geom.get("type")
    coords = geom.get("coordinates") or []
    raw_rings = []
    if gtype == "Polygon":
        raw_rings.extend(coords)
    elif gtype == "MultiPolygon":
        for poly in coords:
            raw_rings.extend(poly)
    out = []
    for ring in raw_rings:
        if len(ring) < 3:
            continue
        pts = []
        for coord in ring:
            mx, my = lonlat_to_merc(coord[0], coord[1])
            pts.append((mx - origin_mx, my - origin_my))
        if pts[0] == pts[-1] and len(pts) > 3:
            pts.pop()
        if len(pts) >= 3:
            out.append(pts)
    return out


def bbox_of_rings(rings: list[list[tuple[float, float]]]) -> tuple[float, float, float, float]:
    xs = [p[0] for r in rings for p in r]
    ys = [p[1] for r in rings for p in r]
    return min(xs), min(ys), max(xs), max(ys)


def point_in_ring(px: float, py: float, ring: list[tuple[float, float]]) -> bool:
    inside = False
    n = len(ring)
    j = n - 1
    for i in range(n):
        xi, yi = ring[i]
        xj, yj = ring[j]
        if (yi > py) != (yj > py) and px < (xj - xi) * (py - yi) / (yj - yi) + xi:
            inside = not inside
        j = i
    return inside


def point_in_rings(px: float, py: float, rings: list[list[tuple[float, float]]]) -> bool:
    # Paridad even-odd (soporta anillos exteriores + huecos)
    inside = False
    for r in rings:
        if point_in_ring(px, py, r):
            inside = not inside
    return inside


def dist_point_to_segment_sq(
    px: float, py: float, ax: float, ay: float, bx: float, by: float
) -> float:
    dx = bx - ax
    dy = by - ay
    l2 = dx * dx + dy * dy
    if l2 <= 1e-9:
        return (px - ax) ** 2 + (py - ay) ** 2
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / l2))
    cx = ax + t * dx
    cy = ay + t * dy
    return (px - cx) ** 2 + (py - cy) ** 2


def dist_point_to_rings(px: float, py: float, rings: list[list[tuple[float, float]]]) -> float:
    best_sq = float("inf")
    for r in rings:
        n = len(r)
        for i in range(n):
            ax, ay = r[i]
            bx, by = r[(i + 1) % n]
            d2 = dist_point_to_segment_sq(px, py, ax, ay, bx, by)
            if d2 < best_sq:
                best_sq = d2
    return math.sqrt(best_sq)


def simplify_ring(ring: list[tuple[float, float]], min_step_m: float = 3.0) -> list[tuple[float, float]]:
    if len(ring) <= 12 or min_step_m <= 0.0:
        return ring
    step_sq = min_step_m * min_step_m
    out = [ring[0]]
    for pt in ring[1:-1]:
        lx, ly = out[-1]
        if (pt[0] - lx) ** 2 + (pt[1] - ly) ** 2 >= step_sq:
            out.append(pt)
    out.append(ring[-1])
    return out if len(out) >= 3 else ring


def build_poly_grid(
    items: list[tuple[tuple[float, float, float, float], list[list[tuple[float, float]]], int]],
    cell_m: float = 1000.0,
) -> tuple[dict[tuple[int, int], list[int]], list[int]]:
    grid: dict[tuple[int, int], list[int]] = defaultdict(list)
    oversized: list[int] = []
    for idx, (bb, _rings, _meta) in enumerate(items):
        x0 = math.floor(bb[0] / cell_m)
        x1 = math.floor(bb[2] / cell_m)
        y0 = math.floor(bb[1] / cell_m)
        y1 = math.floor(bb[3] / cell_m)
        if (x1 - x0 + 1) * (y1 - y0 + 1) > 2500:
            oversized.append(idx)
            continue
        for gx in range(x0, x1 + 1):
            for gy in range(y0, y1 + 1):
                grid[(gx, gy)].append(idx)
    return grid, oversized


def download_or_load_json(cache_file: Path, refresh: bool, fetch_fn) -> dict | list:
    if cache_file.exists() and not refresh:
        return json.loads(cache_file.read_text(encoding="utf-8"))
    t0 = time.perf_counter()
    data = fetch_fn()
    cache_file.parent.mkdir(parents=True, exist_ok=True)
    cache_file.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")
    print(f"    -> guardado {cache_file.name} ({cache_file.stat().st_size / 1024:.1f} KB, {time.perf_counter() - t0:.1f} s)")
    return data


def download_all_sources(
    cache_dir: Path,
    comunas: list[tuple[str, int]],
    refresh: bool,
) -> dict:
    com_names = [n for n, _ in comunas]
    com_norm_set = {norm_txt(n) for n in com_names}
    cur_coms_sorted = sorted(com_norm_set)
    com_sql = expand_comuna_sql_variants(com_names)

    # Si cambió la lista de comunas en roles.bin (ej. se agregó TALCA), invalidar caché automáticamente
    meta_file = cache_dir / ".comunas_cache.json"
    if not refresh:
        if meta_file.exists():
            try:
                cached = json.loads(meta_file.read_text(encoding="utf-8"))
                cached_coms = sorted(norm_txt(c) for c in cached.get("comunas", []))
            except Exception:
                cached_coms = []
            if cached_coms != cur_coms_sorted:
                print(
                    f"AVISO: Cambiaron las comunas en roles.bin ({len(cached_coms)} -> {len(cur_coms_sorted)}); "
                    "actualizando caché de Entorno V2 automáticamente..."
                )
                refresh = True
        else:
            # Caché previo sin manifiesto: comprobar si ya están presentes todas las comunas
            lu_file = cache_dir / "minvu_limites_urbanos.json"
            if lu_file.exists():
                print(
                    "AVISO: Caché previo sin manifiesto de comunas; actualizando caché de Entorno V2..."
                )
                refresh = True

    # 1. MINVU Límites Urbanos (layer 30 Maule + fallback nacional si hay comunas fuera de Maule)
    print("\n[1/5] MINVU — Límites Urbanos (Radio Urbano real por comuna)...")
    def fetch_minvu_lu():
        feats = query_arcgis_all(
            f"{MINVU_PRC_MAULE_BASE}/30",
            where="1=1",
            out_fields="COM,NOM,INSTRUM,P_DO",
            max_allowable_offset=0.00003,
        )
        kept = [f for f in feats if norm_txt(f.get("attributes", {}).get("COM", "")) in com_norm_set]
        found_coms = {norm_txt(f["attributes"]["COM"]) for f in kept}
        missing = com_norm_set - found_coms
        if missing:
            nac_feats = query_arcgis_all(
                MINVU_LU_NACIONAL,
                where=f"UPPER(COM) IN {com_sql}",
                out_fields="COM,NOM,INSTRUM,P_DO",
                max_allowable_offset=0.00003,
            )
            for f in nac_feats:
                if norm_txt(f.get("attributes", {}).get("COM", "")) in missing:
                    kept.append(f)
        return kept
    urban_feats = download_or_load_json(cache_dir / "minvu_limites_urbanos.json", refresh, fetch_minvu_lu)
    print(f"    {len(urban_feats)} polígono(s) de Radio Urbano para tus comunas.")

    # 2. MINVU PRC Maule (zonificación + Áreas de Riesgo, solo capas de nuestras comunas)
    print("\n[2/5] MINVU — Zonificación PRC y Áreas de Riesgo...")
    def fetch_minvu_prc():
        meta = http_get_json(f"{MINVU_PRC_MAULE_BASE}?f=json")
        zones_out = []
        risk_out = []
        for ly in meta.get("layers", []):
            lid = ly["id"]
            lname = ly["name"]
            if ly.get("geometryType") != "esriGeometryPolygon" or lid == 30:
                continue
            lname_n = norm_txt(lname.replace("_", " "))
            matched_com = next((cn for cn in com_norm_set if cn in lname_n), None)
            if not matched_com:
                continue
            if "ZNE" in lname_n:
                continue
            is_risk = "RIESGO" in lname_n
            info = http_get_json(f"{MINVU_PRC_MAULE_BASE}/{lid}?f=json")
            fnames = {f["name"] for f in info.get("fields", [])}
            want = [c for c in ("COM", "ZONA", "NOM", "UPERM", "OBS", "AREA") if c in fnames]
            feats = query_arcgis_all(
                f"{MINVU_PRC_MAULE_BASE}/{lid}",
                where="1=1",
                out_fields=",".join(want) if want else "*",
                max_allowable_offset=0.00004,
            )
            for f in feats:
                at = f.get("attributes") or {}
                at["_com_norm"] = matched_com
                at["_layer_name"] = lname
                if is_risk:
                    risk_out.append(f)
                else:
                    zones_out.append(f)
            print(f"    capa {lid:2d} ({lname}): {len(feats)} polígonos")
        return {"zones": zones_out, "risk": risk_out}
    prc_data = download_or_load_json(cache_dir / "minvu_prc_maule.json", refresh, fetch_minvu_prc)
    print(f"    {len(prc_data['zones'])} zonas PRC · {len(prc_data['risk'])} áreas de riesgo.")

    # 3. CIREN Catastro Frutícola 2024 (cruce exacto por ROL + especies!)
    print("\n[3/5] CIREN — Catastro Frutícola Maule 2024 (cruce exacto por ROL)...")
    def fetch_ciren_frut():
        return query_arcgis_all(
            CIREN_FRUTICOLA_MAULE,
            where=f"UPPER(desccomu) IN {com_sql}",
            out_fields="desccomu,rolpredi,especie_01,especie_02,especie_03,especie_04",
            return_geometry=False,
            page_size=2000,
        )
    frut_rows = download_or_load_json(cache_dir / "ciren_fruticola_maule.json", refresh, fetch_ciren_frut)
    print(f"    {len(frut_rows)} registros frutales con ROL en tus comunas.")

    # 4. CONAF Uso de la Tierra 2021 (Humedales, Bosque Nativo, Plantaciones, Agrícola)
    print("\n[4/5] CONAF — Humedales y Uso de la Tierra 2021 (solo tus comunas)...")
    def fetch_conaf():
        hum = query_arcgis_all(
            CONAF_USO_MAULE,
            where=f"UPPER(nom_com) IN {com_sql} AND uso_21 LIKE '05%'",
            out_fields="nom_com,uso_21,des_uso_21,sup_ha",
            max_allowable_offset=0.00008,
            page_size=1500,
        )
        bosq = query_arcgis_all(
            CONAF_USO_MAULE,
            where=f"UPPER(nom_com) IN {com_sql} AND (uso_21 LIKE '04%' OR uso_21 LIKE '02%')",
            out_fields="nom_com,uso_21,des_uso_21,sup_ha",
            max_allowable_offset=0.00025,
            page_size=1500,
        )
        return {"humedales": hum, "uso_agro_bosque": bosq}
    conaf_data = download_or_load_json(cache_dir / "conaf_uso_humedales.json", refresh, fetch_conaf)
    print(
        f"    {len(conaf_data['humedales'])} polígonos de Humedales CONAF · "
        f"{len(conaf_data['uso_agro_bosque'])} polígonos de Bosque/Agrícola."
    )

    # 5. MMA Humedales Urbanos declarados (1,2 MB nacional, filtrado por comuna)
    print("\n[5/5] MMA — Humedales Urbanos declarados...")
    def fetch_mma_hum():
        zbytes = http_get_bytes(MMA_HUM_URBANOS_ZIP, timeout=30)
        kept = []
        with zipfile.ZipFile(io.BytesIO(zbytes)) as zf:
            for nm in zf.namelist():
                if nm.lower().endswith(".geojson"):
                    gj = json.loads(zf.read(nm).decode("utf-8", "replace"))
                    for f in gj.get("features", []):
                        cn = norm_txt((f.get("properties") or {}).get("comuna", ""))
                        if cn in com_norm_set:
                            kept.append(f)
        return kept
    mma_hum = download_or_load_json(cache_dir / "mma_humedales_urbanos.json", refresh, fetch_mma_hum)
    print(f"    {len(mma_hum)} humedal(es) urbano(s) MMA en tus comunas.")

    cache_dir.mkdir(parents=True, exist_ok=True)
    meta_file.write_text(
        json.dumps({"comunas": cur_coms_sorted}, ensure_ascii=False, indent=2),
        encoding="utf-8",
    )

    return {
        "urban": urban_feats,
        "prc_zones": prc_data["zones"],
        "prc_risk": prc_data["risk"],
        "frut_rows": frut_rows,
        "conaf_hum": conaf_data["humedales"],
        "conaf_uso": conaf_data["uso_agro_bosque"],
        "mma_hum": mma_hum,
    }


def load_remates_tgr(
    cache_dir: Path,
    com_name_to_code: dict[str, int],
    role_to_idxs: dict[tuple[int, int, int], list[int]],
) -> list[dict]:
    """
    Lee remates TGR opcionales desde `data/entorno/remates_tgr.csv` (o `.tsv` / `.json`)
    copiados o exportados desde https://remates.tgr.cl/.
    Acepta `Rol Avaluo` en formato `LINARES-00288-033`, `7301-288-33` o `288-33` (+ columna `comuna`).
    """
    # Crear plantilla de ejemplo si no existe todavía
    tmpl = cache_dir / "remates_tgr.example.csv"
    if not tmpl.exists():
        cache_dir.mkdir(parents=True, exist_ok=True)
        tmpl.write_text(
            "comuna,nombre_deudor,ubicacion,expediente,rol_avaluo,tasacion,fecha_remate,tribunal,url_pdf\n"
            "LINARES,NOMBRE DE EJEMPLO,CALLE 123,1234-2025-LINARES,LINARES-00288-033,350607748,,,\n",
            encoding="utf-8",
        )

    rows: list[dict] = []
    json_p = cache_dir / "remates_tgr.json"
    csv_p = cache_dir / "remates_tgr.csv"
    tsv_p = cache_dir / "remates_tgr.tsv"

    raw_items: list[dict] = []
    if json_p.exists():
        loaded = json.loads(json_p.read_text(encoding="utf-8-sig"))
        if isinstance(loaded, list):
            raw_items = loaded
    elif csv_p.exists() or tsv_p.exists():
        src_p = csv_p if csv_p.exists() else tsv_p
        text = src_p.read_text(encoding="utf-8-sig")
        first_line = text.splitlines()[0] if text.splitlines() else ""
        if "\t" in first_line:
            delim = "\t"
        elif first_line.count(";") > first_line.count(","):
            delim = ";"
        else:
            delim = ","
        for row in csv.DictReader(io.StringIO(text), delimiter=delim):
            raw_items.append(row)

    def pick_field(norm_row: dict[str, str], *keys: str) -> str:
        for k in keys:
            v = norm_row.get(k)
            if v is not None and str(v).strip():
                return str(v).strip()
        return ""

    for it in raw_items:
        norm_row = {
            re.sub(r"[^a-z0-9]+", " ", norm_txt(str(k)).lower()).strip(): str(v or "").strip()
            for k, v in it.items()
            if k is not None
        }
        com_raw = norm_txt(pick_field(norm_row, "comuna", "nombrecomuna", "nombre comuna"))
        com_code = com_name_to_code.get(com_raw, 0)
        rol_raw = pick_field(norm_row, "rol avaluo", "rolavaluo", "rol")
        if not rol_raw:
            continue

        man = pred = 0
        # 1) Formato TGR: "LINARES-00288-033" o "SAN JAVIER-00123-004"
        m_txt = re.match(r"^\s*([A-Za-zÁÉÍÓÚÜÑáéíóúüñ ]+?)[-\s]+(\d+)[-\s]+(\d+)\s*$", rol_raw)
        # 2) Formato numérico: "7301-288-33" o "288-33"
        m_num = re.match(r"^\s*(\d+)[-\s]+(\d+)(?:[-\s]+(\d+))?\s*$", rol_raw)
        if m_txt:
            com_from_rol = norm_txt(m_txt.group(1))
            if com_from_rol in com_name_to_code:
                com_code = com_name_to_code[com_from_rol]
            man, pred = int(m_txt.group(2)), int(m_txt.group(3))
        elif m_num:
            if m_num.group(3):
                com_code = int(m_num.group(1))
                man, pred = int(m_num.group(2)), int(m_num.group(3))
            else:
                man, pred = int(m_num.group(1)), int(m_num.group(2))
        else:
            continue

        if not com_code:
            continue
        pids = role_to_idxs.get((com_code, man, pred), [])
        if not pids:
            continue
        tas_str = pick_field(norm_row, "tasacion", "monto tasacion")
        tas_raw = re.sub(r"[^\d]", "", tas_str)
        tasacion = int(tas_raw) if tas_raw else 0
        deudor = pick_field(norm_row, "nombre de deudor", "nombre deudor", "deudor")
        ubicacion = pick_field(norm_row, "ubicacion inmueble", "ubicacion", "direccion")
        expediente = pick_field(
            norm_row,
            "exp administrativo",
            "expediente",
            "identificacionexpedienteadm",
            "identificacion expediente adm",
        )
        fecha = pick_field(norm_row, "fecha remate", "fecharemate")
        tribunal = pick_field(norm_row, "tribunal", "juzgado")
        url_pdf = pick_field(norm_row, "url pdf", "urlpdf")
        rows.append(
            {
                "pids": pids,
                "deudor": deudor,
                "ubicacion": ubicacion,
                "fecha": fecha,
                "tasacion": tasacion,
                "expediente": expediente,
                "tribunal": tribunal,
                "url_pdf": url_pdf,
            }
        )
    return rows


class Arena:
    def __init__(self) -> None:
        self.buf = bytearray()
        self.map: dict[str, tuple[int, int]] = {}

    def add(self, text: str) -> tuple[int, int]:
        if not text:
            return 0, 0
        hit = self.map.get(text)
        if hit is not None:
            return hit
        enc = text.encode("utf-8")
        off = len(self.buf)
        self.buf.extend(enc)
        val = (off, len(enc))
        self.map[text] = val
        return val


def build_entorno_bin(roles_bin: Path, cache_dir: Path, output_bin: Path, refresh: bool) -> None:
    t_total = time.perf_counter()
    origin_mx, origin_my, comunas, props = load_roles_bin(roles_bin)
    com_name_to_code = {norm_txt(n): code for n, code in comunas}
    print(f"Comunas objetivo desde roles.bin ({len(comunas)}): " + ", ".join(f"{n} ({c})" for n, c in comunas))
    print(f"Propiedades en roles.bin: {len(props):,}".replace(",", "."))

    # Índice exacto (com_code, man, pred) -> [prop_idx, ...]
    role_to_idxs: dict[tuple[int, int, int], list[int]] = defaultdict(list)
    for i, (cc, m, p, _cx, _cy) in enumerate(props):
        role_to_idxs[(cc, m, p)].append(i)

    raw = download_all_sources(cache_dir, comunas, refresh)
    remates = load_remates_tgr(cache_dir, com_name_to_code, role_to_idxs)
    print(f"\nRemates TGR cruzados por ROL: {len(remates)}")

    t_proc = time.perf_counter()
    n_props = len(props)
    dist_urbano = [-1.0] * n_props
    prc_zone_idx = [0xFFFFFFFF] * n_props
    frut_mask = [0] * n_props
    flags = [0] * n_props
    dist_humedal = [65535] * n_props
    remate_idx_arr = [0xFFFF] * n_props
    conaf_uso_idx = [255] * n_props

    # 1. Polígonos overlay: Radio Urbano (kind 0), Humedal CONAF (1), Humedal MMA (2), Riesgo PRC (3)
    urban_items = []
    for f in raw["urban"]:
        rings = [simplify_ring(r, 4.0) for r in rings_from_esri_geom(f.get("geometry"), origin_mx, origin_my)]
        if not rings:
            continue
        at = f.get("attributes") or {}
        com_c = com_name_to_code.get(norm_txt(at.get("COM", "")), 0)
        nm = str(at.get("NOM") or at.get("COM") or "Límite urbano").strip()
        urban_items.append((bbox_of_rings(rings), rings, (com_c, nm)))

    wetland_items = []
    for f in raw["conaf_hum"]:
        rings = [simplify_ring(r, 5.0) for r in rings_from_esri_geom(f.get("geometry"), origin_mx, origin_my)]
        if not rings:
            continue
        at = f.get("attributes") or {}
        com_c = com_name_to_code.get(norm_txt(at.get("nom_com", "")), 0)
        nm = str(at.get("des_uso_21") or "Humedal CONAF").split(",")[1].strip() if "," in str(at.get("des_uso_21") or "") else "Humedal CONAF"
        wetland_items.append((bbox_of_rings(rings), rings, (com_c, nm, 1)))
    for f in raw["mma_hum"]:
        rings = [simplify_ring(r, 4.0) for r in rings_from_geojson_geom(f.get("geometry"), origin_mx, origin_my)]
        if not rings:
            continue
        pr = f.get("properties") or {}
        com_c = com_name_to_code.get(norm_txt(pr.get("comuna", "")), 0)
        nm = str(pr.get("nombre_humedal") or "Humedal Urbano").strip()
        wetland_items.append((bbox_of_rings(rings), rings, (com_c, nm, 2)))

    riesgo_items = []
    for f in raw["prc_risk"]:
        rings = [simplify_ring(r, 4.0) for r in rings_from_esri_geom(f.get("geometry"), origin_mx, origin_my)]
        if not rings:
            continue
        at = f.get("attributes") or {}
        com_c = com_name_to_code.get(at.get("_com_norm", ""), 0)
        nm = str(at.get("NOM") or at.get("ZONA") or "Área de Riesgo PRC").strip()
        riesgo_items.append((bbox_of_rings(rings), rings, (com_c, nm)))

    # 2. Zonas PRC (solo para asignación por centroide, no se guardan como overlay pesado)
    prc_zones_table: list[tuple[str, str, str, str]] = []
    prc_zone_map: dict[tuple[str, str, str], int] = {}
    prc_items = []
    for f in raw["prc_zones"]:
        rings = rings_from_esri_geom(f.get("geometry"), origin_mx, origin_my)
        if not rings:
            continue
        at = f.get("attributes") or {}
        com_lbl = str(at.get("COM") or at.get("_com_norm") or "").strip()
        zona = str(at.get("ZONA") or "").strip()
        nom = str(at.get("NOM") or "").strip()
        uperm = str(at.get("UPERM") or "").strip()[:180]
        zkey = (norm_txt(com_lbl), zona, nom)
        zi = prc_zone_map.get(zkey)
        if zi is None:
            zi = len(prc_zones_table)
            prc_zone_map[zkey] = zi
            prc_zones_table.append((com_lbl, zona, nom, uperm))
        prc_items.append((bbox_of_rings(rings), rings, zi))

    # 3. CONAF uso de suelo (Bosque Nativo / Plantaciones / Terrenos Agrícolas)
    conaf_uso_names: list[str] = []
    conaf_uso_map: dict[str, int] = {}
    conaf_items = []
    for f in raw["conaf_uso"]:
        rings = rings_from_esri_geom(f.get("geometry"), origin_mx, origin_my)
        if not rings:
            continue
        at = f.get("attributes") or {}
        code = str(at.get("uso_21") or "")
        desc = str(at.get("des_uso_21") or "").strip()
        short = desc.split(",")[1].strip() if "," in desc else (desc or code)
        if code.startswith("0402") or code.startswith("0403"):
            short = f"Bosque Nativo ({short})" if "Nativo" not in short else short
            ub = ENV_HAS_BOSQUE_NATIVO
        elif code.startswith("0401"):
            short = "Plantación Forestal"
            ub = ENV_HAS_PLANTACION
        elif code.startswith("02"):
            short = "Terreno Agrícola"
            ub = ENV_HAS_USO_AGRICOLA
        else:
            ub = 0
        ui = conaf_uso_map.get(short)
        if ui is None:
            ui = len(conaf_uso_names)
            if ui >= 254:
                continue
            conaf_uso_map[short] = ui
            conaf_uso_names.append(short)
        conaf_items.append((bbox_of_rings(rings), rings, (ui, ub)))

    # === Cruce espacial con grilla acelerada + respaldo oversized ===
    urban_grid, urban_over = build_poly_grid(
        [(bb, rs, i) for i, (bb, rs, _) in enumerate(urban_items)], cell_m=1000.0
    )
    urban_bbs = [bb for bb, _, _ in urban_items]
    urban_rings = [rs for _, rs, _ in urban_items]

    wet_grid, wet_over = build_poly_grid(
        [(bb, rs, i) for i, (bb, rs, _) in enumerate(wetland_items)], cell_m=1000.0
    )
    wet_bbs = [bb for bb, _, _ in wetland_items]
    wet_rings = [rs for _, rs, _ in wetland_items]

    risk_grid, risk_over = build_poly_grid(
        [(bb, rs, i) for i, (bb, rs, _) in enumerate(riesgo_items)], cell_m=500.0
    )
    prc_grid, prc_over = build_poly_grid(
        [(bb, rs, zi) for bb, rs, zi in prc_items], cell_m=500.0
    )
    conaf_grid, conaf_over = build_poly_grid(
        [(bb, rs, meta[0]) for bb, rs, meta in conaf_items], cell_m=1000.0
    )

    print(f"\nCruzando {n_props:,} predios contra capas espaciales...".replace(",", "."))
    for i, (_cc, _m, _p, cx, cy) in enumerate(props):
        # Radio Urbano: check inside via grid first, then exact distance to closest bbox candidates
        inside_u = False
        gx, gy = math.floor(cx / 1000.0), math.floor(cy / 1000.0)
        u_cands = list(urban_grid.get((gx, gy), ())) + urban_over
        for uidx in u_cands:
            bb = urban_bbs[uidx]
            if bb[0] <= cx <= bb[2] and bb[1] <= cy <= bb[3] and point_in_rings(cx, cy, urban_rings[uidx]):
                inside_u = True
                break
        if inside_u:
            dist_urbano[i] = 0.0
            flags[i] |= ENV_IN_URBANO
        elif urban_bbs:
            # Lower bound to each urban bbox -> only measure exact segment distance to the closest few!
            cands = []
            for uidx, bb in enumerate(urban_bbs):
                dx = 0.0 if bb[0] <= cx <= bb[2] else min(abs(cx - bb[0]), abs(cx - bb[2]))
                dy = 0.0 if bb[1] <= cy <= bb[3] else min(abs(cy - bb[1]), abs(cy - bb[3]))
                cands.append((dx * dx + dy * dy, uidx))
            cands.sort()
            best_d = float("inf")
            for lb_sq, uidx in cands[:4]:
                if lb_sq > best_d * best_d:
                    break
                d = dist_point_to_rings(cx, cy, urban_rings[uidx])
                if d < best_d:
                    best_d = d
            dist_urbano[i] = best_d if best_d < 1e9 else -1.0

        # Humedales
        inside_h = False
        for widx in list(wet_grid.get((gx, gy), ())) + wet_over:
            bb = wet_bbs[widx]
            if bb[0] <= cx <= bb[2] and bb[1] <= cy <= bb[3] and point_in_rings(cx, cy, wet_rings[widx]):
                inside_h = True
                break
        if inside_h:
            dist_humedal[i] = 0
            flags[i] |= ENV_IN_HUMEDAL | ENV_NEAR_HUMEDAL_200
        elif wet_bbs:
            best_lb_sq = float("inf")
            best_w = -1
            for widx, bb in enumerate(wet_bbs):
                dx = 0.0 if bb[0] <= cx <= bb[2] else min(abs(cx - bb[0]), abs(cx - bb[2]))
                dy = 0.0 if bb[1] <= cy <= bb[3] else min(abs(cy - bb[1]), abs(cy - bb[3]))
                lb_sq = dx * dx + dy * dy
                if lb_sq < best_lb_sq:
                    best_lb_sq = lb_sq
                    best_w = widx
            if best_w >= 0 and best_lb_sq <= 25_000_000.0:  # <= 5 km: distancia exacta a segmento
                d = dist_point_to_rings(cx, cy, wet_rings[best_w])
                dm = min(int(round(d)), 65535)
                dist_humedal[i] = dm
                if dm <= 200:
                    flags[i] |= ENV_NEAR_HUMEDAL_200
            elif best_w >= 0:
                dist_humedal[i] = min(int(round(math.sqrt(best_lb_sq))), 65535)

        # PRC zona & riesgo (solo si está dentro de algún límite urbano o cerca)
        pgx, pgy = math.floor(cx / 500.0), math.floor(cy / 500.0)
        for pidx in list(prc_grid.get((pgx, pgy), ())) + prc_over:
            bb, rs, zi = prc_items[pidx]
            if bb[0] <= cx <= bb[2] and bb[1] <= cy <= bb[3] and point_in_rings(cx, cy, rs):
                prc_zone_idx[i] = zi
                break
        for ridx in list(risk_grid.get((pgx, pgy), ())) + risk_over:
            bb, rs, _ = riesgo_items[ridx]
            if bb[0] <= cx <= bb[2] and bb[1] <= cy <= bb[3] and point_in_rings(cx, cy, rs):
                flags[i] |= ENV_IN_PRC_RIESGO
                break

        # CONAF uso 2021
        for cidx in list(conaf_grid.get((gx, gy), ())) + conaf_over:
            bb, rs, (ui, ub) = conaf_items[cidx]
            if bb[0] <= cx <= bb[2] and bb[1] <= cy <= bb[3] and point_in_rings(cx, cy, rs):
                conaf_uso_idx[i] = ui
                flags[i] |= ub
                break

    # 4. CIREN Frutícola — cruce EXACTO 1-a-1 por ROL (`com_code, manzana, predio`)!
    species_counter: Counter[str] = Counter()
    role_species: dict[int, set[str]] = defaultdict(set)
    frut_matched = 0
    for row in raw["frut_rows"]:
        at = row.get("attributes") or {}
        com_code = com_name_to_code.get(norm_txt(str(at.get("desccomu") or "")), 0)
        rol_str = str(at.get("rolpredi") or "").strip()
        m = re.match(r"^\s*(\d+)[-\s]+(\d+)\s*$", rol_str)
        if not com_code or not m:
            continue
        man, pred = int(m.group(1)), int(m.group(2))
        pids = role_to_idxs.get((com_code, man, pred), [])
        if not pids:
            continue
        sps = []
        for col in ("especie_01", "especie_02", "especie_03", "especie_04"):
            val = norm_txt(str(at.get(col) or ""))
            if val and val not in ("SIN DATO", "NULL", "NONE", "-"):
                sps.append(val)
                species_counter[val] += 1
        if not sps:
            continue
        frut_matched += 1
        for pid in pids:
            role_species[pid].update(sps)

    top_species = [sp for sp, _ in species_counter.most_common(31)]
    sp_to_bit = {sp: (1 << i) for i, sp in enumerate(top_species)}
    for pid, sps in role_species.items():
        mask = 0
        for sp in sps:
            mask |= sp_to_bit.get(sp, 1 << 31)
        frut_mask[pid] = mask
        flags[pid] |= ENV_HAS_FRUTAL

    # 5. Remates TGR — cruce EXACTO por ROL
    for r_i, rm in enumerate(remates):
        if r_i >= 65535:
            break
        for pid in rm["pids"]:
            flags[pid] |= ENV_EN_REMATE_TGR
            remate_idx_arr[pid] = r_i

    # === Empaquetar binario ENV2BIN1 ===
    arena = Arena()
    props_buf = bytearray()
    for i in range(n_props):
        props_buf.extend(
            _PROP_STRUCT.pack(
                dist_urbano[i],
                prc_zone_idx[i],
                frut_mask[i],
                flags[i],
                dist_humedal[i],
                remate_idx_arr[i],
                conaf_uso_idx[i],
                0,
            )
        )

    frut_sp_buf = bytearray()
    for sp in top_species:
        frut_sp_buf.extend(_STR_REF.pack(*arena.add(sp)))

    conaf_usos_buf = bytearray()
    for nm in conaf_uso_names:
        conaf_usos_buf.extend(_STR_REF.pack(*arena.add(nm)))

    prc_zones_buf = bytearray()
    for com_lbl, zona, nom, uperm in prc_zones_table:
        co, cl = arena.add(com_lbl)
        zo, zl = arena.add(zona)
        no, nl = arena.add(nom)
        uo, ul = arena.add(uperm)
        prc_zones_buf.extend(_ZONE_STRUCT.pack(co, cl, zo, zl, no, nl, uo, ul))

    remates_buf = bytearray()
    for rm in remates:
        pid0 = rm["pids"][0]
        fo, fl = arena.add(rm["fecha"])
        eo, el = arena.add(rm["expediente"])
        to, tl = arena.add(rm["tribunal"])
        uo, ul = arena.add(rm["url_pdf"])
        do, dl = arena.add(rm.get("deudor", ""))
        lo, ll = arena.add(rm.get("ubicacion", ""))
        remates_buf.extend(
            _REMATE_STRUCT.pack(
                pid0, rm["tasacion"], fo, fl, eo, el, to, tl, uo, ul, do, dl, lo, ll
            )
        )

    frut_texts_buf = bytearray()
    for pid in sorted(role_species.keys()):
        txt = ", ".join(sorted(role_species[pid]))
        frut_texts_buf.extend(_FRUT_TXT_STRUCT.pack(pid, *arena.add(txt)))

    rings_buf = bytearray()
    verts_buf = bytearray()
    num_rings = 0
    num_verts = 0

    def pack_overlay(items, kind_fixed=None) -> bytearray:
        nonlocal num_rings, num_verts
        buf = bytearray()
        for _bb, rings, meta in items:
            com_c = meta[0]
            nm = meta[1]
            kind = kind_fixed if kind_fixed is not None else meta[2]
            rs_start = num_rings
            for r in rings:
                vs_start = num_verts
                for vx, vy in r:
                    verts_buf.extend(_VERT_STRUCT.pack(vx, vy))
                rings_buf.extend(_RING_STRUCT.pack(vs_start, len(r)))
                num_verts += len(r)
                num_rings += 1
            no, nl = arena.add(nm)
            buf.extend(_POLY_STRUCT.pack(rs_start, len(rings), no, nl, com_c, kind))
        return buf

    urban_buf = pack_overlay(urban_items, kind_fixed=0)
    wet_buf = pack_overlay(wetland_items, kind_fixed=None)
    risk_buf = pack_overlay(riesgo_items, kind_fixed=3)

    str_bytes = bytes(arena.buf)

    off = _HDR_STRUCT.size
    props_off = off; off += len(props_buf)
    frut_sp_off = off; off += len(frut_sp_buf)
    conaf_usos_off = off; off += len(conaf_usos_buf)
    prc_zones_off = off; off += len(prc_zones_buf)
    remates_off = off; off += len(remates_buf)
    frut_texts_off = off; off += len(frut_texts_buf)
    urban_off = off; off += len(urban_buf)
    wet_off = off; off += len(wet_buf)
    risk_off = off; off += len(risk_buf)
    rings_off = off; off += len(rings_buf)
    verts_off = off; off += len(verts_buf)
    strings_off = off

    hdr = _HDR_STRUCT.pack(
        b"ENV2BIN1",
        3,
        n_props,
        len(top_species),
        len(conaf_uso_names),
        len(prc_zones_table),
        len(remates),
        len(role_species),
        len(urban_items),
        len(wetland_items),
        len(riesgo_items),
        num_rings,
        num_verts,
        len(str_bytes),
        props_off,
        frut_sp_off,
        conaf_usos_off,
        prc_zones_off,
        remates_off,
        frut_texts_off,
        urban_off,
        wet_off,
        risk_off,
        rings_off,
        verts_off,
        strings_off,
        origin_mx,
        origin_my,
    )

    output_bin.parent.mkdir(parents=True, exist_ok=True)
    with open(output_bin, "wb") as fh:
        fh.write(hdr)
        fh.write(props_buf)
        fh.write(frut_sp_buf)
        fh.write(conaf_usos_buf)
        fh.write(prc_zones_buf)
        fh.write(remates_buf)
        fh.write(frut_texts_buf)
        fh.write(urban_buf)
        fh.write(wet_buf)
        fh.write(risk_buf)
        fh.write(rings_buf)
        fh.write(verts_buf)
        fh.write(str_bytes)

    n_urb = sum(1 for fl in flags if fl & ENV_IN_URBANO)
    n_prc = sum(1 for z in prc_zone_idx if z != 0xFFFFFFFF)
    n_rsk = sum(1 for fl in flags if fl & ENV_IN_PRC_RIESGO)
    n_hum = sum(1 for fl in flags if fl & ENV_IN_HUMEDAL)
    n_hum200 = sum(1 for fl in flags if fl & ENV_NEAR_HUMEDAL_200)
    n_frut = len(role_species)
    n_bn = sum(1 for fl in flags if fl & ENV_HAS_BOSQUE_NATIVO)
    n_pf = sum(1 for fl in flags if fl & ENV_HAS_PLANTACION)
    n_ag = sum(1 for fl in flags if fl & ENV_HAS_USO_AGRICOLA)

    print(f"\nBinario V2 generado: {output_bin} ({output_bin.stat().st_size / (1024 * 1024):.2f} MB)")
    print(f"  Dentro Radio Urbano:  {n_urb:,}".replace(",", "."))
    print(f"  Con Zona PRC:         {n_prc:,} (en riesgo PRC: {n_rsk:,})".replace(",", "."))
    print(f"  En Humedal / <=200m:  {n_hum:,} / {n_hum200:,}".replace(",", "."))
    print(f"  Frutales CIREN (ROL): {n_frut:,} predios ({frut_matched:,} filas cruzadas, {len(top_species)} especies top)".replace(",", "."))
    print(f"  CONAF 2021:           Bosque Nativo={n_bn:,} | Plantación={n_pf:,} | Agrícola={n_ag:,}".replace(",", "."))
    print(f"  Remates TGR (ROL):    {len(remates)}")
    print(f"  Overlay polígonos:    {len(urban_items)} urbanos, {len(wetland_items)} humedales, {len(riesgo_items)} riesgo PRC")
    print(f"  Cruce espacial:       {time.perf_counter() - t_proc:.2f} s | Total: {time.perf_counter() - t_total:.2f} s")


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Descarga fuentes públicas gratuitas V2 (Radio Urbano/PRC, Frutales CIREN, Humedales CONAF/MMA, Remates TGR) solo para las comunas de roles.bin."
    )
    ap.add_argument("--roles-bin", type=Path, default=DEFAULT_ROLES_BIN)
    ap.add_argument("--cache-dir", type=Path, default=DEFAULT_CACHE_DIR)
    ap.add_argument("--output", type=Path, default=DEFAULT_OUTPUT_BIN)
    ap.add_argument("--forzar", action="store_true", help="Vuelve a descargar todas las capas ignorando caché local.")
    args = ap.parse_args()

    if not args.roles_bin.exists():
        print(f"ERROR: No se encontró {args.roles_bin}. Ejecuta primero exportar_binario.py.")
        return 1

    _src = PROJECT_ROOT / "src"
    if str(_src) not in sys.path:
        sys.path.insert(0, str(_src))
    from visor_roles_etl.pipelines.entorno import is_entorno_up_to_date
    if not args.forzar and is_entorno_up_to_date(args.roles_bin, args.cache_dir, args.output):
        print(f"entorno_v2.bin al día (caché exacto): {args.output}")
        return 0

    build_entorno_bin(args.roles_bin, args.cache_dir, args.output, args.forzar)
    _src = PROJECT_ROOT / "src"
    if str(_src) not in sys.path:
        sys.path.insert(0, str(_src))
    from visor_roles_etl.pipelines.entorno import save_entorno_signature
    save_entorno_signature(args.roles_bin, args.cache_dir)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
