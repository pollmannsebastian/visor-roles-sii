"""Descubrimiento dinámico nacional de servicios ArcGIS (Todo Chile: XV..XII)."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path

from visor_roles_etl.core.chile import REGION_BY_ROMAN, normalize_name, region_for_sii_code

MINVU_IPT_ROOT = "https://geoide.minvu.cl/server/rest/services/IPT"
MINVU_LU_NACIONAL = f"{MINVU_IPT_ROOT}/Limites_Urbanos/FeatureServer/0"
MINVU_AREA_RIESGO_NACIONAL = f"{MINVU_IPT_ROOT}/IPT_AREA_RIESGO/FeatureServer/0"
CIREN_FRUTICOLA_ROOT = "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/CATASTRO_FRUTICOLA/MapServer"
CONAF_USO_ROOT = "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/USO_DE_LA_TIERRA_CUT_CONAF/MapServer"


def active_regions_from_comunas(comunas: list[tuple[str, int]]) -> list[str]:
    """Devuelve lista ordenada de códigos romanos de región presentes en `roles.bin`."""
    regs: set[str] = set()
    for name, code in comunas:
        regs.add(region_for_sii_code(code, name).roman)
    return sorted(regs, key=lambda r: REGION_BY_ROMAN[r].order)


def match_region_layer(layer_name: str, region_roman: str) -> bool:
    """True si el nombre de una capa o servicio ArcGIS corresponde a `region_roman`."""
    meta = REGION_BY_ROMAN.get(region_roman)
    if not meta:
        return False
    norm = normalize_name(layer_name)
    return any(normalize_name(tok) in norm for tok in meta.arcgis_tokens)


def entorno_input_signature(roles_bin: Path, cache_dir: Path) -> str:
    h = hashlib.blake2b(digest_size=16)
    if roles_bin.exists():
        st = roles_bin.stat()
        h.update(f"roles|{st.st_size}|{st.st_mtime_ns}\n".encode("utf-8"))
    for p in sorted(cache_dir.glob("*.json")) + sorted(cache_dir.glob("remates_tgr.*")):
        if p.name.startswith("."):
            continue
        st = p.stat()
        h.update(f"{p.name}|{st.st_size}|{st.st_mtime_ns}\n".encode("utf-8"))
    return h.hexdigest()


def is_entorno_up_to_date(roles_bin: Path, cache_dir: Path, output_bin: Path) -> bool:
    sig_file = cache_dir / ".entorno_build_cache.json"
    if not output_bin.exists() or not sig_file.exists():
        return False
    try:
        cached = json.loads(sig_file.read_text(encoding="utf-8"))
        return cached.get("sig") == entorno_input_signature(roles_bin, cache_dir)
    except (OSError, ValueError):
        return False


def save_entorno_signature(roles_bin: Path, cache_dir: Path) -> None:
    sig_file = cache_dir / ".entorno_build_cache.json"
    sig_file.parent.mkdir(parents=True, exist_ok=True)
    sig_file.write_text(
        json.dumps({"sig": entorno_input_signature(roles_bin, cache_dir)}, indent=2),
        encoding="utf-8",
    )

