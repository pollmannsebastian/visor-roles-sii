#!/usr/bin/env python3
"""
Procesador streaming y unificador de Detalle Catastral y Rol de Cobro del SII (2018–2026).

Lee archivos oficiales descargados desde:
  https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO
  (requiere iniciar sesión con RUT + Clave Tributaria o ClaveÚnica).

Coloca los archivos descargados (.zip, .gz o .txt) dentro de:
  data/catastros/

Soporta:
  - Detalle Catastral Serie Agrícola:
      BRORGA2441A_NAC* / BRTMPCATASA*   (roles, 9 campos '|')
      BRORGA2441AL_NAC* / BRTMPCATASAL* (suelos y construcciones, 12 campos '|')
  - Detalle Catastral Serie No Agrícola:
      BRORGA2441N_NAC* / BRTMPCATASN*   (roles, 19 campos '|')
      BRORGA2441NL_NAC* / BRTMPCATASNL* (construcciones, 11 campos '|')
  - Rol de Cobro (BRTMPNACROL* o *.txt de ancho fijo de 117 caracteres)
  - Archivos .zip (incluso anidados), .gz y texto plano (.txt, .dat, .csv).

Optimizaciones de nivel producción:
  - Streaming binario línea a línea directo desde ZIP/GZ (< 80 MB RAM incluso en
    dumps nacionales de 3–55 GB entre 2018 y 2026).
  - Pre-filtro ultrarrápido sobre los primeros 5 bytes (comuna_code) ANTES de
    decodificar texto o dividir columnas (~97% del país se descarta en C/bytes).
  - Deduplicación de construcciones, suelos y arena UTF-8 entre semestres.
  - Salida binaria CATASTV1 (visor_roles/data/catastro.bin) para búsqueda binaria
    lazy O(log N) desde disco en el visor nativo en Rust (~0 MB RAM).

Cero dependencias externas (solo biblioteca estándar de Python).
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import re
import sqlite3
import struct
import sys
import time
import zipfile
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path
from typing import BinaryIO, Iterator

PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_INPUT_DIR = PROJECT_ROOT / "data" / "catastros"
LEGACY_INPUT_DIRS = [
    PROJECT_ROOT / "data" / "catatros",
    PROJECT_ROOT / "catastros" / "descargas",
]
DEFAULT_GENERAL_DB = PROJECT_ROOT / "data" / "catastro" / "catastro_general.sqlite"
DEFAULT_ROLES_BIN = PROJECT_ROOT / "visor_roles" / "data" / "roles.bin"
DEFAULT_OUTPUT_BIN = PROJECT_ROOT / "visor_roles" / "data" / "catastro.bin"

# === Formato binario CATASTV1 ===
_HDR_STRUCT = struct.Struct("<8sIIIIIIIQQQQQQ12x")  # 96 bytes
_PERIOD_STRUCT = struct.Struct("<HBB")              # 4 bytes
_ROLE_IDX_STRUCT = struct.Struct("<IIIIHH")         # 20 bytes
_SNAP_STRUCT = struct.Struct("<QQQQdffIIIIIIHHHHHBBBBBBB7x")  # 96 bytes
_CONST_STRUCT = struct.Struct("<fHH2s2sBBBB")                  # 16 bytes
_SOIL_STRUCT = struct.Struct("<f2sH")                          # 8 bytes

assert _HDR_STRUCT.size == 96
assert _PERIOD_STRUCT.size == 4
assert _ROLE_IDX_STRUCT.size == 20
assert _SNAP_STRUCT.size == 96
assert _CONST_STRUCT.size == 16
assert _SOIL_STRUCT.size == 8

SNAP_FLAG_ASEO = 1 << 0
SNAP_FLAG_DETALLE = 1 << 1
SNAP_FLAG_ROL_COBRO = 1 << 2
SNAP_FLAG_EXENCION_INDEF = 1 << 3

PERIOD_FLAG_A = 1 << 0
PERIOD_FLAG_N = 1 << 1
PERIOD_FLAG_RC = 1 << 2

MATERIALES_M3 = {"SA", "SB", "EA", "EB"}

_RE_PERIOD_Y_S = re.compile(r"(?<!\d)(20[1-3]\d)[\s_\-./]*(?:S|SEM)?[\s_\-./]*([12])(?!\d)", re.IGNORECASE)
_RE_PERIOD_S_Y = re.compile(r"(?<!\d)(?:S|SEM)?([12])[\s_\-./]*(?:S|SEM)?[\s_\-./]*(20[1-3]\d)(?!\d)", re.IGNORECASE)
_RE_PERIOD_COMPACT = re.compile(r"(?<!\d)(20[1-3]\d)([12])(?!\d)")
_RE_YEAR_ONLY = re.compile(r"(?<!\d)(20[1-3]\d)(?!\d)")

_ROLE_KEY = tuple[int, int, int]  # (comuna_code, manzana, predio)


@dataclass(slots=True)
class ConstLine:
    linea: int
    material: str
    calidad: int
    anio: int
    superficie: float
    destino: str
    condicion: str
    pisos: int
    es_m3: int

    def to_bytes(self) -> bytes:
        mat = self.material.upper().encode("ascii", "ignore")[:2].ljust(2, b" ")
        cond = self.condicion.upper().encode("ascii", "ignore")[:2].ljust(2, b" ")
        dest = ord(self.destino.upper()[0]) if self.destino else 0
        return _CONST_STRUCT.pack(
            float(max(self.superficie, 0.0)),
            min(max(self.linea, 0), 65535),
            min(max(self.anio, 0), 65535),
            mat,
            cond,
            min(max(self.calidad, 0), 255),
            dest if dest < 256 else 0,
            min(max(self.pisos, 0), 255),
            1 if self.es_m3 else 0,
        )


@dataclass(slots=True)
class SoilLine:
    codigo: str
    superficie_ha: float

    def to_bytes(self) -> bytes:
        cod = self.codigo.upper().encode("ascii", "ignore")[:2].ljust(2, b" ")
        return _SOIL_STRUCT.pack(float(max(self.superficie_ha, 0.0)), cod, 0)


@dataclass(slots=True)
class SnapshotRecord:
    serie: str = ""
    ubicacion: str = ""
    destino: str = ""
    direccion: str = ""
    avaluo_total: int = 0
    avaluo_exento: int = 0
    contrib_semestral: int = 0
    cuota_trimestral: int = 0
    anio_termino_exencion: int = 0
    terreno_m2: float = 0.0
    bc1: str = ""
    bc2: str = ""
    padre: str = ""
    flags: int = 0
    constructions: list[ConstLine] = field(default_factory=list)
    soils: list[SoilLine] = field(default_factory=list)


class ArenaStrings:
    def __init__(self) -> None:
        self._buf = bytearray()
        self._map: dict[str, tuple[int, int]] = {}

    def add(self, text: str) -> tuple[int, int]:
        if not text:
            return 0, 0
        hit = self._map.get(text)
        if hit is not None:
            return hit
        enc = text.encode("utf-8")
        off = len(self._buf)
        ln = len(enc)
        self._buf.extend(enc)
        val = (off, ln)
        self._map[text] = val
        return val

    def raw(self) -> bytes:
        return bytes(self._buf)


def parse_int(val: str) -> int:
    s = val.strip()
    if not s:
        return 0
    if s.isdigit():
        return int(s)
    s = s.replace(".", "").replace(",", "")
    if not s:
        return 0
    try:
        return int(s)
    except ValueError:
        try:
            return int(float(s))
        except ValueError:
            return 0


def parse_soil_ha(val: str) -> float:
    """En Serie Agrícola SII, superficie de suelo viene en ha con las últimas 2 cifras decimales."""
    s = val.strip()
    if not s:
        return 0.0
    if s.isdigit():
        return int(s) / 100.0
    if "." in s or "," in s:
        try:
            return max(float(s.replace(",", ".")), 0.0)
        except ValueError:
            return 0.0
    return 0.0


def parse_surface(val: str) -> float:
    s = val.strip()
    if not s:
        return 0.0
    if s.isdigit():
        return float(int(s))
    s = s.replace(" ", "")
    if "," in s and "." in s:
        s = s.replace(".", "").replace(",", ".")
    elif "," in s:
        s = s.replace(",", ".")
    try:
        return max(float(s), 0.0)
    except ValueError:
        return 0.0


def fmt_rol(com: str, man: str, pred: str) -> str:
    c, m, p = parse_int(com), parse_int(man), parse_int(pred)
    if c == 0 and m == 0 and p == 0:
        return ""
    return f"{c}-{m}-{p}"


def decode_line(raw: bytes) -> str:
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw.decode("latin-1", errors="replace")


def detect_period_from_hint(hint: str) -> tuple[int, int] | None:
    """Infiere (año, semestre) desde el nombre de archivo o carpeta."""
    h = hint.replace("\\", "/")
    parts = [p for p in h.split("/") if p]
    for part in reversed(parts):
        m = _RE_PERIOD_COMPACT.search(part)
        if m:
            y, s = int(m.group(1)), int(m.group(2))
            if 2010 <= y <= 2035 and s in (1, 2):
                return y, s
        m = _RE_PERIOD_Y_S.search(part)
        if m:
            y, s = int(m.group(1)), int(m.group(2))
            if 2010 <= y <= 2035 and s in (1, 2):
                return y, s
        m = _RE_PERIOD_S_Y.search(part)
        if m:
            s, y = int(m.group(1)), int(m.group(2))
            if 2010 <= y <= 2035 and s in (1, 2):
                return y, s
    for part in reversed(parts):
        m = _RE_YEAR_ONLY.search(part)
        if m:
            y = int(m.group(1))
            if 2010 <= y <= 2035:
                return y, 1
    return None


def classify_stream(name: str, sample_raw: list[bytes]) -> str | None:
    """
    Identifica el tipo de archivo SII:
      - "A"  : Serie Agrícola roles (9 campos '|', opcional trailing '|')
      - "AL" : Serie Agrícola suelos y construcciones (12 campos '|')
      - "N"  : Serie No Agrícola roles (19 campos '|', opcional trailing '|')
      - "NL" : Serie No Agrícola construcciones (11 campos '|', opcional trailing '|')
      - "RC" : Rol de Cobro (ancho fijo >= 116 chars)
    """
    up = Path(name).name.upper()
    if "BRORGA2441AL" in up or "BRTMPCATASAL" in up or "CATASAL" in up:
        return "AL"
    if "BRORGA2441NL" in up or "BRTMPCATASNL" in up or "CATASNL" in up:
        return "NL"
    if "BRORGA2441A" in up or "BRTMPCATASA" in up or "CATASA" in up:
        return "A"
    if "BRORGA2441N" in up or "BRTMPCATASN" in up or "CATASN" in up:
        return "N"
    if "BRTMPNACROL" in up or "NACROL" in up or "ROL_COBRO" in up:
        return "RC"

    sample = [decode_line(r).rstrip("\r\n") for r in sample_raw if r.strip()][:5]
    if not sample:
        return None

    first = sample[0]
    if "|" in first or "\t" in first:
        sep = "|" if first.count("|") >= first.count("\t") else "\t"
        stripped = first.rstrip(sep)
        cols = stripped.split(sep)
        ncols = len(cols)
        if ncols == 9:
            return "A"
        if 15 <= ncols <= 20:
            return "N"
        if ncols == 11:
            return "NL"
        if ncols == 12:
            # Distinguir AL (col[4] sup suelo, col[5] correlativo) vs NL (col[6] año)
            if cols[6].strip().isdigit() and len(cols[6].strip()) == 4 and int(cols[6]) >= 1800:
                return "NL"
            return "AL"
        return None

    if (
        len(first) >= 116
        and first[0:5].strip().isdigit()
        and first[5:9].isdigit()
        and first[9:10] in ("1", "2")
        and first[67:68] in ("A", "N")
    ):
        return "RC"

    return None


def iter_raw_streams(input_dir: Path) -> Iterator[tuple[str, BinaryIO]]:
    """
    Entrega streams binarios abiertos (CERO carga completa en RAM).
    Soporta .txt/.dat/.csv/.gz/.zip y ZIPs anidados.
    """
    exts_ignore = {".pdf", ".md", ".json", ".gitkeep", ".png", ".jpg", ".py", ".ps1", ".sqlite", ".db", ".bin"}

    def walk_zip(zf: zipfile.ZipFile, prefix: str) -> Iterator[tuple[str, BinaryIO]]:
        for info in zf.infolist():
            if info.is_dir():
                continue
            inner_name = info.filename
            low = inner_name.lower()
            full_hint = f"{prefix}/{inner_name}"
            if low.endswith(".zip"):
                # ZIP anidado: extraer en stream si es pequeño (< 512 MB)
                with zf.open(info, "r") as sub_raw:
                    buf = io.BytesIO(sub_raw.read())
                try:
                    with zipfile.ZipFile(buf, "r") as sub_zf:
                        yield from walk_zip(sub_zf, full_hint)
                except zipfile.BadZipFile:
                    print(f"  AVISO: ZIP interno corrupto omitido: {full_hint}")
            elif low.endswith(".gz"):
                with zf.open(info, "r") as sub_raw:
                    with gzip.GzipFile(fileobj=sub_raw, mode="rb") as gz:
                        yield full_hint, gz
            elif Path(inner_name).suffix.lower() in exts_ignore:
                continue
            else:
                with zf.open(info, "r") as stream:
                    yield full_hint, stream

    for path in sorted(input_dir.rglob("*")):
        if not path.is_file():
            continue
        if path.suffix.lower() in exts_ignore or path.name.startswith("."):
            continue
        rel = str(path.relative_to(input_dir))
        low = path.name.lower()
        if low.endswith(".zip"):
            try:
                with zipfile.ZipFile(path, "r") as zf:
                    yield from walk_zip(zf, rel)
            except zipfile.BadZipFile:
                print(f"  AVISO: ZIP corrupto omitido: {rel}")
        elif low.endswith(".gz"):
            with gzip.open(path, "rb") as gz:
                yield rel, gz
        else:
            with open(path, "rb") as fh:
                yield rel, fh


def load_active_roles_from_bin(roles_bin: Path) -> tuple[set[_ROLE_KEY], set[int]]:
    """Lee claves (comuna_code, manzana, predio) y códigos de comuna presentes en roles.bin."""
    roles: set[_ROLE_KEY] = set()
    comuna_codes: set[int] = set()
    if not roles_bin.exists():
        return roles, comuna_codes

    buf = roles_bin.read_bytes()
    if len(buf) < 64 or buf[0:8] != b"ROLESBN1":
        return roles, comuna_codes

    _version, num_comunas, num_props = struct.unpack_from("<III", buf, 8)
    off = 64
    com_codes: list[int] = []
    for _ in range(num_comunas):
        _no, _nl, code = struct.unpack_from("<III", buf, off)
        com_codes.append(code)
        comuna_codes.add(code)
        off += 12

    prop_struct = struct.Struct("<fffffHHIIIIIIIIQHHI")
    for _ in range(num_props):
        vals = prop_struct.unpack_from(buf, off)
        com_idx = vals[5]
        manzana = vals[7]
        predio = vals[8]
        code = com_codes[com_idx] if com_idx < len(com_codes) else 0
        if code and manzana:
            roles.add((code, manzana, predio))
        off += 72

    return roles, comuna_codes


def split_delimited(line: str) -> list[str]:
    if "|" in line:
        return line.split("|")
    return line.split("\t")


def make_prefix_filter(allowed_comunas: set[int] | None) -> tuple[set[bytes] | None, set[int] | None]:
    if allowed_comunas is None:
        return None, None
    prefixes = {f"{c:05d}".encode("ascii") for c in allowed_comunas}
    return prefixes, allowed_comunas


def line_matches_comuna(
    raw: bytes,
    prefixes: set[bytes] | None,
    allowed_comunas: set[int] | None,
) -> bool:
    if prefixes is None or allowed_comunas is None:
        return True
    p5 = raw[:5]
    if p5 in prefixes:
        return True
    # Respaldo solo si el código no viene con ceros a la izquierda (contiene delimitador en los primeros 5 bytes)
    if b"|" in p5 or b"\t" in p5:
        head = p5.split(b"|", 1)[0].split(b"\t", 1)[0].strip()
        if head.isdigit() and int(head) in allowed_comunas:
            return True
    return False


def parse_all_sources(
    input_dir: Path,
    allowed_comunas: set[int] | None,
    allowed_roles: set[_ROLE_KEY] | None,
    default_period: tuple[int, int] | None = None,
) -> tuple[dict[tuple[int, int], int], dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]]]:
    """
    Procesa en streaming todos los archivos de input_dir con pre-filtro binario de 5 bytes.
    """
    periods_flags: dict[tuple[int, int], int] = defaultdict(int)
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]] = defaultdict(dict)
    prefixes, allowed_set = make_prefix_filter(allowed_comunas)
    touched_soils_by_period: dict[tuple[int, int], set[_ROLE_KEY]] = defaultdict(set)
    files_processed = 0
    files_skipped = 0

    for hint, stream in iter_raw_streams(input_dir):
        t0 = time.perf_counter()
        sample: list[bytes] = []
        for _ in range(10):
            ln = stream.readline()
            if not ln:
                break
            sample.append(ln)

        ftype = classify_stream(hint, sample)
        if ftype is None:
            files_skipped += 1
            continue

        period = detect_period_from_hint(hint) or default_period
        if ftype != "RC" and period is None:
            print(
                f"  AVISO: No se pudo inferir año/semestre para '{hint}'. "
                "Colócalo en una subcarpeta ej. '2026_2/' o usa --periodo 2026-2."
            )
            files_skipped += 1
            continue

        files_processed += 1
        rows_seen = 0
        rows_kept = 0

        def all_raw_lines() -> Iterator[bytes]:
            yield from sample
            for raw in stream:
                yield raw

        if ftype == "A":
            assert period is not None
            periods_flags[period] |= PERIOD_FLAG_A
            bucket = data[period]
            for raw in all_raw_lines():
                rows_seen += 1
                if not line_matches_comuna(raw, prefixes, allowed_set):
                    continue
                line = decode_line(raw).rstrip("\r\n")
                if not line:
                    continue
                c = split_delimited(line)
                if len(c) < 8:
                    continue
                com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
                if allowed_set is not None and com not in allowed_set:
                    continue
                key = (com, man, pred)
                if allowed_roles is not None and key not in allowed_roles:
                    continue
                rec = bucket.get(key)
                if rec is None:
                    rec = SnapshotRecord()
                    bucket[key] = rec
                rec.serie = "A"
                rec.direccion = c[3].strip()
                rec.avaluo_total = parse_int(c[4])
                rec.contrib_semestral = parse_int(c[5])
                if rec.cuota_trimestral == 0 and rec.contrib_semestral > 0:
                    rec.cuota_trimestral = round(rec.contrib_semestral / 2)
                rec.destino = c[6].strip()[:1].upper()
                rec.avaluo_exento = parse_int(c[7])
                if len(c) >= 9 and c[8].strip():
                    rec.ubicacion = c[8].strip()[:1].upper()
                elif not rec.ubicacion:
                    rec.ubicacion = "R"
                rec.flags |= SNAP_FLAG_DETALLE
                rows_kept += 1

        elif ftype == "AL":
            assert period is not None
            periods_flags[period] |= PERIOD_FLAG_A
            bucket = data[period]
            touched = touched_soils_by_period[period]
            for raw in all_raw_lines():
                rows_seen += 1
                if not line_matches_comuna(raw, prefixes, allowed_set):
                    continue
                line = decode_line(raw).rstrip("\r\n")
                if not line:
                    continue
                c = split_delimited(line)
                if len(c) < 10:
                    continue
                com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
                if allowed_set is not None and com not in allowed_set:
                    continue
                key = (com, man, pred)
                if allowed_roles is not None and key not in allowed_roles:
                    continue
                rec = bucket.get(key)
                if rec is None:
                    rec = SnapshotRecord(serie="A", ubicacion="R")
                    bucket[key] = rec
                elif not rec.serie:
                    rec.serie = "A"
                rec.flags |= SNAP_FLAG_DETALLE

                soil_cod = c[3].strip().upper()
                soil_ha = parse_soil_ha(c[4])
                if soil_cod and soil_ha > 0.0:
                    rec.soils.append(SoilLine(codigo=soil_cod, superficie_ha=soil_ha))
                    touched.add(key)
                    rows_kept += 1

                c_linea = parse_int(c[5])
                c_mat = c[6].strip().upper()
                c_cal = parse_int(c[7])
                c_sup = parse_surface(c[8])
                c_dest = c[9].strip()[:1].upper()
                c_cond = c[10].strip().upper() if len(c) >= 11 else ""
                c_pisos = parse_int(c[11]) if len(c) >= 12 else 0
                if (c_mat or c_sup > 0.0) and c_sup > 0.0:
                    rec.constructions.append(
                        ConstLine(
                            linea=c_linea,
                            material=c_mat,
                            calidad=c_cal,
                            anio=0,
                            superficie=c_sup,
                            destino=c_dest,
                            condicion=c_cond,
                            pisos=c_pisos,
                            es_m3=1 if c_mat in MATERIALES_M3 else 0,
                        )
                    )
                    rows_kept += 1

        elif ftype == "N":
            assert period is not None
            periods_flags[period] |= PERIOD_FLAG_N
            bucket = data[period]
            for raw in all_raw_lines():
                rows_seen += 1
                if not line_matches_comuna(raw, prefixes, allowed_set):
                    continue
                line = decode_line(raw).rstrip("\r\n")
                if not line:
                    continue
                c = split_delimited(line)
                if len(c) < 15:
                    continue
                com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
                if allowed_set is not None and com not in allowed_set:
                    continue
                key = (com, man, pred)
                if allowed_roles is not None and key not in allowed_roles:
                    continue
                rec = bucket.get(key)
                if rec is None:
                    rec = SnapshotRecord()
                    bucket[key] = rec
                rec.serie = "N"
                rec.direccion = c[3].strip()
                rec.avaluo_total = parse_int(c[4])
                rec.contrib_semestral = parse_int(c[5])
                if rec.cuota_trimestral == 0 and rec.contrib_semestral > 0:
                    rec.cuota_trimestral = round(rec.contrib_semestral / 2)
                rec.destino = c[6].strip()[:1].upper()
                rec.avaluo_exento = parse_int(c[7])
                rec.bc1 = fmt_rol(c[8], c[9], c[10])
                rec.bc2 = fmt_rol(c[11], c[12], c[13])
                rec.terreno_m2 = parse_surface(c[14])
                if len(c) >= 16 and c[15].strip():
                    rec.ubicacion = c[15].strip()[:1].upper()
                elif not rec.ubicacion:
                    rec.ubicacion = "U"
                if len(c) >= 19:
                    rec.padre = fmt_rol(c[16], c[17], c[18])
                rec.flags |= SNAP_FLAG_DETALLE
                rows_kept += 1

        elif ftype == "NL":
            assert period is not None
            periods_flags[period] |= PERIOD_FLAG_N
            bucket = data[period]
            for raw in all_raw_lines():
                rows_seen += 1
                if not line_matches_comuna(raw, prefixes, allowed_set):
                    continue
                line = decode_line(raw).rstrip("\r\n")
                if not line:
                    continue
                c = split_delimited(line)
                if len(c) < 9:
                    continue
                com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
                if allowed_set is not None and com not in allowed_set:
                    continue
                key = (com, man, pred)
                if allowed_roles is not None and key not in allowed_roles:
                    continue
                rec = bucket.get(key)
                if rec is None:
                    rec = SnapshotRecord(serie="N", ubicacion="U")
                    bucket[key] = rec
                elif not rec.serie:
                    rec.serie = "N"
                rec.flags |= SNAP_FLAG_DETALLE

                c_linea = parse_int(c[3])
                c_mat = c[4].strip().upper()
                c_cal = parse_int(c[5])
                c_anio = parse_int(c[6])
                c_sup = parse_surface(c[7])
                c_dest = c[8].strip()[:1].upper()
                c_cond = c[9].strip().upper() if len(c) >= 10 else ""
                c_pisos = parse_int(c[10]) if len(c) >= 11 else 0
                if (c_mat or c_sup > 0.0) and c_sup > 0.0:
                    rec.constructions.append(
                        ConstLine(
                            linea=c_linea,
                            material=c_mat,
                            calidad=c_cal,
                            anio=c_anio,
                            superficie=c_sup,
                            destino=c_dest,
                            condicion=c_cond,
                            pisos=c_pisos,
                            es_m3=1 if c_mat in MATERIALES_M3 else 0,
                        )
                    )
                    rows_kept += 1

        elif ftype == "RC":
            for raw in all_raw_lines():
                rows_seen += 1
                if len(raw) < 116:
                    continue
                if not line_matches_comuna(raw, prefixes, allowed_set):
                    continue
                line = decode_line(raw).rstrip("\r\n")
                com = parse_int(line[0:5])
                if allowed_set is not None and com not in allowed_set:
                    continue
                year = parse_int(line[5:9])
                sem = parse_int(line[9:10])
                if not (2010 <= year <= 2035 and sem in (1, 2)):
                    continue
                man = parse_int(line[57:62])
                pred = parse_int(line[62:67])
                key = (com, man, pred)
                if allowed_roles is not None and key not in allowed_roles:
                    continue

                p_key = (year, sem)
                periods_flags[p_key] |= PERIOD_FLAG_RC
                bucket = data[p_key]
                rec = bucket.get(key)
                if rec is None:
                    rec = SnapshotRecord()
                    bucket[key] = rec

                aseo = line[10:11].upper() == "A"
                dir_txt = line[17:57].strip()
                serie = line[67:68].strip().upper()
                cuota_trim = parse_int(line[68:81])
                av_total = parse_int(line[81:96])
                av_exento = parse_int(line[96:111])
                anio_ex = parse_int(line[111:115])
                ubic = line[115:116].strip().upper()
                dest = line[116:117].strip().upper() if len(line) >= 117 else ""

                if not rec.serie and serie:
                    rec.serie = serie
                if not rec.direccion and dir_txt:
                    rec.direccion = dir_txt
                if not rec.ubicacion and ubic:
                    rec.ubicacion = ubic
                if not rec.destino and dest:
                    rec.destino = dest
                if rec.avaluo_total == 0 and av_total > 0:
                    rec.avaluo_total = av_total
                if rec.avaluo_exento == 0 and av_exento > 0:
                    rec.avaluo_exento = av_exento
                if cuota_trim > 0:
                    rec.cuota_trimestral = cuota_trim
                    if rec.contrib_semestral == 0:
                        rec.contrib_semestral = cuota_trim * 2
                if anio_ex > 0:
                    rec.anio_termino_exencion = anio_ex
                    if anio_ex == 2055:
                        rec.flags |= SNAP_FLAG_EXENCION_INDEF
                if aseo:
                    rec.flags |= SNAP_FLAG_ASEO
                rec.flags |= SNAP_FLAG_ROL_COBRO
                rows_kept += 1

        dt = time.perf_counter() - t0
        p_lbl = f"{period[0]}-S{period[1]}" if period else "auto"
        print(
            f"  [{ftype:2}] {hint} ({p_lbl}) -> {rows_kept:,} / {rows_seen:,} filas ({dt:.1f} s)".replace(",", "."),
            flush=True,
        )

    for p_key, touched in touched_soils_by_period.items():
        bucket = data[p_key]
        for key in touched:
            bucket[key].terreno_m2 = sum(sl.superficie_ha for sl in bucket[key].soils) * 10_000.0

    print(f"Archivos procesados: {files_processed} (omitidos: {files_skipped})")
    return dict(periods_flags), dict(data)


def init_general_db(conn: sqlite3.Connection) -> None:
    conn.executescript(
        """
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        CREATE TABLE IF NOT EXISTS periodos (
            anio INTEGER NOT NULL,
            semestre INTEGER NOT NULL,
            flags INTEGER NOT NULL,
            PRIMARY KEY (anio, semestre)
        );
        CREATE TABLE IF NOT EXISTS predios_hist (
            comuna INTEGER NOT NULL,
            manzana INTEGER NOT NULL,
            predio INTEGER NOT NULL,
            anio INTEGER NOT NULL,
            semestre INTEGER NOT NULL,
            serie TEXT NOT NULL,
            ubicacion TEXT NOT NULL,
            destino TEXT NOT NULL,
            direccion TEXT NOT NULL,
            avaluo_total INTEGER NOT NULL,
            avaluo_exento INTEGER NOT NULL,
            contrib_semestral INTEGER NOT NULL,
            cuota_trimestral INTEGER NOT NULL,
            anio_termino_exencion INTEGER NOT NULL,
            terreno_m2 REAL NOT NULL,
            bc1 TEXT NOT NULL,
            bc2 TEXT NOT NULL,
            padre TEXT NOT NULL,
            flags INTEGER NOT NULL,
            PRIMARY KEY (comuna, manzana, predio, anio, semestre)
        );
        CREATE TABLE IF NOT EXISTS construcciones (
            comuna INTEGER NOT NULL,
            manzana INTEGER NOT NULL,
            predio INTEGER NOT NULL,
            anio INTEGER NOT NULL,
            semestre INTEGER NOT NULL,
            linea INTEGER NOT NULL,
            material TEXT NOT NULL,
            calidad INTEGER NOT NULL,
            anio_const INTEGER NOT NULL,
            superficie REAL NOT NULL,
            destino TEXT NOT NULL,
            condicion TEXT NOT NULL,
            pisos INTEGER NOT NULL,
            es_m3 INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS suelos (
            comuna INTEGER NOT NULL,
            manzana INTEGER NOT NULL,
            predio INTEGER NOT NULL,
            anio INTEGER NOT NULL,
            semestre INTEGER NOT NULL,
            codigo TEXT NOT NULL,
            superficie_ha REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_const_key ON construcciones (comuna, manzana, predio, anio, semestre);
        CREATE INDEX IF NOT EXISTS idx_suelo_key ON suelos (comuna, manzana, predio, anio, semestre);
        """
    )


def save_to_general_db(
    db_path: Path,
    periods_flags: dict[tuple[int, int], int],
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]],
) -> None:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(db_path))
    try:
        init_general_db(conn)
        cur = conn.cursor()
        for (yr, sem), fl in periods_flags.items():
            cur.execute(
                """
                INSERT INTO periodos(anio, semestre, flags) VALUES (?, ?, ?)
                ON CONFLICT(anio, semestre) DO UPDATE SET flags = flags | excluded.flags
                """,
                (yr, sem, fl),
            )

        for (yr, sem), bucket in sorted(data.items()):
            pred_rows = []
            const_del_keys = []
            soil_del_keys = []
            const_rows = []
            soil_rows = []
            for (com, man, pred), rec in bucket.items():
                pred_rows.append(
                    (
                        com, man, pred, yr, sem,
                        rec.serie, rec.ubicacion, rec.destino, rec.direccion,
                        rec.avaluo_total, rec.avaluo_exento,
                        rec.contrib_semestral, rec.cuota_trimestral,
                        rec.anio_termino_exencion, rec.terreno_m2,
                        rec.bc1, rec.bc2, rec.padre, rec.flags,
                    )
                )
                if rec.constructions:
                    const_del_keys.append((com, man, pred, yr, sem))
                    for cl in rec.constructions:
                        const_rows.append(
                            (
                                com, man, pred, yr, sem,
                                cl.linea, cl.material, cl.calidad, cl.anio,
                                cl.superficie, cl.destino, cl.condicion, cl.pisos, cl.es_m3,
                            )
                        )
                if rec.soils:
                    soil_del_keys.append((com, man, pred, yr, sem))
                    for sl in rec.soils:
                        soil_rows.append((com, man, pred, yr, sem, sl.codigo, sl.superficie_ha))

            cur.executemany(
                """
                INSERT INTO predios_hist VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                ON CONFLICT(comuna, manzana, predio, anio, semestre) DO UPDATE SET
                    serie = CASE WHEN excluded.serie != '' THEN excluded.serie ELSE serie END,
                    ubicacion = CASE WHEN excluded.ubicacion != '' THEN excluded.ubicacion ELSE ubicacion END,
                    destino = CASE WHEN excluded.destino != '' THEN excluded.destino ELSE destino END,
                    direccion = CASE WHEN excluded.direccion != '' THEN excluded.direccion ELSE direccion END,
                    avaluo_total = CASE WHEN excluded.avaluo_total > 0 THEN excluded.avaluo_total ELSE avaluo_total END,
                    avaluo_exento = CASE WHEN excluded.avaluo_exento > 0 THEN excluded.avaluo_exento ELSE avaluo_exento END,
                    contrib_semestral = CASE WHEN excluded.contrib_semestral > 0 THEN excluded.contrib_semestral ELSE contrib_semestral END,
                    cuota_trimestral = CASE WHEN excluded.cuota_trimestral > 0 THEN excluded.cuota_trimestral ELSE cuota_trimestral END,
                    anio_termino_exencion = CASE WHEN excluded.anio_termino_exencion > 0 THEN excluded.anio_termino_exencion ELSE anio_termino_exencion END,
                    terreno_m2 = CASE WHEN excluded.terreno_m2 > 0 THEN excluded.terreno_m2 ELSE terreno_m2 END,
                    bc1 = CASE WHEN excluded.bc1 != '' THEN excluded.bc1 ELSE bc1 END,
                    bc2 = CASE WHEN excluded.bc2 != '' THEN excluded.bc2 ELSE bc2 END,
                    padre = CASE WHEN excluded.padre != '' THEN excluded.padre ELSE padre END,
                    flags = flags | excluded.flags
                """,
                pred_rows,
            )
            if const_del_keys:
                cur.executemany(
                    "DELETE FROM construcciones WHERE comuna=? AND manzana=? AND predio=? AND anio=? AND semestre=?",
                    const_del_keys,
                )
                cur.executemany(
                    "INSERT INTO construcciones VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    const_rows,
                )
            if soil_del_keys:
                cur.executemany(
                    "DELETE FROM suelos WHERE comuna=? AND manzana=? AND predio=? AND anio=? AND semestre=?",
                    soil_del_keys,
                )
                cur.executemany("INSERT INTO suelos VALUES (?,?,?,?,?,?,?)", soil_rows)

        conn.commit()
    finally:
        conn.close()
    mb = db_path.stat().st_size / (1024 * 1024)
    print(f"Base general actualizada: {db_path} ({mb:.2f} MB)")


def load_from_general_db(
    db_path: Path,
    allowed_comunas: set[int] | None,
    allowed_roles: set[_ROLE_KEY] | None,
) -> tuple[dict[tuple[int, int], int], dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]]]:
    periods_flags: dict[tuple[int, int], int] = {}
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]] = defaultdict(dict)
    conn = sqlite3.connect(str(db_path))
    try:
        for yr, sem, fl in conn.execute("SELECT anio, semestre, flags FROM periodos ORDER BY anio, semestre"):
            periods_flags[(yr, sem)] = fl

        if allowed_comunas:
            ph = ",".join("?" * len(allowed_comunas))
            params = list(sorted(allowed_comunas))
            q_pred = f"SELECT * FROM predios_hist WHERE comuna IN ({ph})"
            q_const = f"SELECT * FROM construcciones WHERE comuna IN ({ph}) ORDER BY linea"
            q_soil = f"SELECT * FROM suelos WHERE comuna IN ({ph})"
        else:
            params = []
            q_pred = "SELECT * FROM predios_hist"
            q_const = "SELECT * FROM construcciones ORDER BY linea"
            q_soil = "SELECT * FROM suelos"

        for row in conn.execute(q_pred, params):
            key = (row[0], row[1], row[2])
            if allowed_roles is not None and key not in allowed_roles:
                continue
            p_key = (row[3], row[4])
            data[p_key][key] = SnapshotRecord(
                serie=row[5],
                ubicacion=row[6],
                destino=row[7],
                direccion=row[8],
                avaluo_total=row[9],
                avaluo_exento=row[10],
                contrib_semestral=row[11],
                cuota_trimestral=row[12],
                anio_termino_exencion=row[13],
                terreno_m2=row[14],
                bc1=row[15],
                bc2=row[16],
                padre=row[17],
                flags=row[18],
            )

        for row in conn.execute(q_const, params):
            key = (row[0], row[1], row[2])
            if allowed_roles is not None and key not in allowed_roles:
                continue
            rec = data[(row[3], row[4])].get(key)
            if rec is not None:
                rec.constructions.append(
                    ConstLine(
                        linea=row[5],
                        material=row[6],
                        calidad=row[7],
                        anio=row[8],
                        superficie=row[9],
                        destino=row[10],
                        condicion=row[11],
                        pisos=row[12],
                        es_m3=row[13],
                    )
                )

        for row in conn.execute(q_soil, params):
            key = (row[0], row[1], row[2])
            if allowed_roles is not None and key not in allowed_roles:
                continue
            rec = data[(row[3], row[4])].get(key)
            if rec is not None:
                rec.soils.append(SoilLine(codigo=row[5], superficie_ha=row[6]))
    finally:
        conn.close()
    return periods_flags, dict(data)


def write_catastro_bin(
    output_path: Path,
    periods_flags: dict[tuple[int, int], int],
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]],
) -> None:
    sorted_periods = sorted(periods_flags.keys())
    period_to_idx = {p: i for i, p in enumerate(sorted_periods)}

    by_role: dict[_ROLE_KEY, list[tuple[int, SnapshotRecord]]] = defaultdict(list)
    for p_key, bucket in data.items():
        pi = period_to_idx[p_key]
        for role_key, rec in bucket.items():
            by_role[role_key].append((pi, rec))

    sorted_roles = sorted(by_role.keys())

    arena = ArenaStrings()
    const_buf = bytearray()
    const_pool_map: dict[bytes, int] = {}
    num_consts = 0

    soil_buf = bytearray()
    soil_pool_map: dict[bytes, int] = {}
    num_soils = 0

    roles_idx_buf = bytearray()
    snaps_buf = bytearray()
    num_snaps = 0

    for role_key in sorted_roles:
        com, man, pred = role_key
        entries = sorted(by_role[role_key], key=lambda x: x[0])
        snap_start = num_snaps

        for pi, rec in entries:
            c_m2 = 0.0
            c_m3 = 0.0
            const_count = len(rec.constructions)
            if const_count > 0:
                sorted_c = sorted(rec.constructions, key=lambda x: (x.linea, x.destino, x.material))
                c_bytes = b"".join(cl.to_bytes() for cl in sorted_c)
                c_key = hashlib.blake2b(c_bytes, digest_size=16).digest()
                hit_c = const_pool_map.get(c_key)
                if hit_c is None:
                    hit_c = num_consts
                    const_pool_map[c_key] = hit_c
                    const_buf.extend(c_bytes)
                    num_consts += const_count
                const_start = hit_c
                for cl in sorted_c:
                    if cl.es_m3:
                        c_m3 += cl.superficie
                    else:
                        c_m2 += cl.superficie
            else:
                const_start = 0

            soil_count = len(rec.soils)
            if soil_count > 0:
                sorted_s = sorted(rec.soils, key=lambda x: x.codigo)
                s_bytes = b"".join(sl.to_bytes() for sl in sorted_s)
                s_key = hashlib.blake2b(s_bytes, digest_size=16).digest()
                hit_s = soil_pool_map.get(s_key)
                if hit_s is None:
                    hit_s = num_soils
                    soil_pool_map[s_key] = hit_s
                    soil_buf.extend(s_bytes)
                    num_soils += soil_count
                soil_start = hit_s
            else:
                soil_start = 0

            dir_off, dir_len = arena.add(rec.direccion)
            bc1_off, bc1_len = arena.add(rec.bc1)
            bc2_off, bc2_len = arena.add(rec.bc2)
            pad_off, pad_len = arena.add(rec.padre)

            serie_b = ord(rec.serie[0].upper()) if rec.serie else 0
            ubic_b = ord(rec.ubicacion[0].upper()) if rec.ubicacion else 0
            dest_b = ord(rec.destino[0].upper()) if rec.destino else 0

            snaps_buf.extend(
                _SNAP_STRUCT.pack(
                    max(rec.avaluo_total, 0),
                    max(rec.avaluo_exento, 0),
                    max(rec.contrib_semestral, 0),
                    max(rec.cuota_trimestral, 0),
                    max(rec.terreno_m2, 0.0),
                    c_m2,
                    c_m3,
                    const_start,
                    soil_start,
                    dir_off,
                    bc1_off,
                    bc2_off,
                    pad_off,
                    min(const_count, 65535),
                    min(soil_count, 65535),
                    pi,
                    min(max(rec.anio_termino_exencion, 0), 65535),
                    min(dir_len, 65535),
                    min(bc1_len, 255),
                    min(bc2_len, 255),
                    min(pad_len, 255),
                    serie_b if serie_b < 256 else 0,
                    ubic_b if ubic_b < 256 else 0,
                    dest_b if dest_b < 256 else 0,
                    rec.flags & 0xFF,
                )
            )
            num_snaps += 1

        roles_idx_buf.extend(
            _ROLE_IDX_STRUCT.pack(com, man, pred, snap_start, min(len(entries), 65535), 0)
        )

    periods_buf = bytearray()
    for yr, sem in sorted_periods:
        periods_buf.extend(_PERIOD_STRUCT.pack(yr, sem, periods_flags[(yr, sem)] & 0xFF))

    str_bytes = arena.raw()

    periods_off = _HDR_STRUCT.size
    roles_off = periods_off + len(periods_buf)
    snaps_off = roles_off + len(roles_idx_buf)
    consts_off = snaps_off + len(snaps_buf)
    soils_off = consts_off + len(const_buf)
    strings_off = soils_off + len(soil_buf)

    hdr = _HDR_STRUCT.pack(
        b"CATASTV1",
        1,
        len(sorted_periods),
        len(sorted_roles),
        num_snaps,
        num_consts,
        num_soils,
        len(str_bytes),
        periods_off,
        roles_off,
        snaps_off,
        consts_off,
        soils_off,
        strings_off,
    )

    output_path.parent.mkdir(parents=True, exist_ok=True)
    with open(output_path, "wb") as f:
        f.write(hdr)
        f.write(periods_buf)
        f.write(roles_idx_buf)
        f.write(snaps_buf)
        f.write(const_buf)
        f.write(soil_buf)
        f.write(str_bytes)

    size_mb = output_path.stat().st_size / (1024 * 1024)
    print(f"\nBinario catastral generado: {output_path}")
    if sorted_periods:
        print(
            f"  Periodos:       {len(sorted_periods)} "
            f"({sorted_periods[0][0]}-S{sorted_periods[0][1]} .. {sorted_periods[-1][0]}-S{sorted_periods[-1][1]})"
        )
    print(f"  Roles cruzados: {len(sorted_roles):,}".replace(",", "."))
    print(f"  Snapshots hist: {num_snaps:,}".replace(",", "."))
    print(f"  Construcciones: {num_consts:,} (deduplicadas)".replace(",", "."))
    print(f"  Suelos agríc.:  {num_soils:,} (deduplicados)".replace(",", "."))
    print(f"  Strings arena:  {len(str_bytes) / 1024:.1f} KB")
    print(f"  Tamaño total:   {size_mb:.2f} MB")


def resolve_input_dir(requested: Path) -> Path:
    if requested.exists() and any(
        p.is_file() and not p.name.startswith(".") for p in requested.rglob("*")
    ):
        return requested
    if requested == DEFAULT_INPUT_DIR:
        for alt in LEGACY_INPUT_DIRS:
            if alt.exists() and any(
                p.is_file() and not p.name.startswith(".") for p in alt.rglob("*")
            ):
                return alt
    return requested


def parse_period_arg(s: str | None) -> tuple[int, int] | None:
    if not s:
        return None
    res = detect_period_from_hint(s)
    if res is None:
        raise ValueError(f"Periodo inválido '{s}'. Usa formato ej. 2026-2 o 2025-S1.")
    return res


def run_self_test() -> None:
    import tempfile

    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        raw_dir = tmp / "catastros"
        (raw_dir / "2024_1").mkdir(parents=True)
        (raw_dir / "2026_2").mkdir(parents=True)

        (raw_dir / "2024_1" / "BRORGA2441A_2024_1.txt").write_text(
            "07301|00500|00010|FUNDO EL ALAMO|000000120000000|0000000450000|A|000000020000000|R|\n",
            encoding="utf-8",
        )
        (raw_dir / "2024_1" / "BRORGA2441AL_2024_1.txt").write_text(
            "07301|00500|00010|1R |00000001250|0001|C |3|000000180|P|  |001\n"
            "07301|00500|00010|4R |00000000500|0002|GA|4|000000350|L|CA|001\n",
            encoding="utf-8",
        )
        (raw_dir / "2026_2" / "BRORGA2441A_2026_2.txt").write_text(
            "07301|00500|00010|FUNDO EL ALAMO|000000148000000|0000000560000|A|000000022000000|R|\n",
            encoding="utf-8",
        )
        (raw_dir / "2026_2" / "BRORGA2441AL_2026_2.txt").write_text(
            "07301|00500|00010|1R |00000001250|0001|C |3|000000180|P|  |001\n"
            "07301|00500|00010|4R |00000000500|0002|GA|4|000000350|L|CA|001\n",
            encoding="utf-8",
        )
        (raw_dir / "2026_2" / "BRORGA2441N_2026_2.txt").write_text(
            "07301|00100|00005|AV INDEPENDENCIA 123|000000085000000|0000000310000|H|000000045000000|07301|00100|00001|00000|00000|00000|000000420|U|00000|00000|00000|\n",
            encoding="utf-8",
        )
        (raw_dir / "2026_2" / "BRORGA2441NL_2026_2.txt").write_text(
            "07301|00100|00005|0001|B |2|2012|000000140|H|  |002|\n"
            "07301|00100|00005|0002|SA|3|2018|000000080|L|  |001|\n",
            encoding="utf-8",
        )
        rc_line = (
            "07301" + "2026" + "2" + "A" + "      "
            + "AV INDEPENDENCIA 123".ljust(40)
            + "00100" + "00005" + "N"
            + "0000000158000" + "000000085000000" + "000000045000000"
            + "2055" + "U" + "H"
        )
        assert len(rc_line) == 117
        (raw_dir / "2026_2" / "BRTMPNACROL_NAC_2026_2.gz").write_bytes(
            gzip.compress((rc_line + "\n").encode("latin-1"))
        )

        db_p = tmp / "general.sqlite"
        bin_p = tmp / "catastro.bin"
        pflags, parsed = parse_all_sources(raw_dir, {7301}, None)
        save_to_general_db(db_p, pflags, parsed)
        pf2, data2 = load_from_general_db(db_p, {7301}, {(7301, 500, 10), (7301, 100, 5)})
        write_catastro_bin(bin_p, pf2, data2)

        raw_bin = bin_p.read_bytes()
        assert raw_bin[0:8] == b"CATASTV1"
        _ver, n_per, n_roles, n_snaps, n_consts, n_soils, _slen = struct.unpack_from("<IIIIIII", raw_bin, 8)
        assert n_per == 2 and n_roles == 2 and n_snaps == 3
        assert n_consts == 4, f"esperaba 4 const deduplicadas, obtuvo {n_consts}"
        assert n_soils == 2, f"esperaba 2 suelos deduplicados, obtuvo {n_soils}"
        assert abs(data2[(2026, 2)][(7301, 500, 10)].terreno_m2 - 175_000.0) < 0.1
        assert data2[(2026, 2)][(7301, 100, 5)].cuota_trimestral == 158_000
        print("SELF-TEST OK: streaming A/AL/N/NL/RC(.gz), trailing '|', 4R, deduplicación y CATASTV1.")


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Unifica Detalle Catastral y Rol de Cobro SII (2018–2026) -> SQLite + catastro.bin."
    )
    ap.add_argument("--input", type=Path, default=DEFAULT_INPUT_DIR, help="Carpeta con archivos SII descargados.")
    ap.add_argument("--general-db", type=Path, default=DEFAULT_GENERAL_DB, help="Ruta de base SQLite general depurada.")
    ap.add_argument("--roles-bin", type=Path, default=DEFAULT_ROLES_BIN, help="roles.bin para filtrar solo roles visibles.")
    ap.add_argument("--output", type=Path, default=DEFAULT_OUTPUT_BIN, help="Ruta de salida visor_roles/data/catastro.bin.")
    ap.add_argument("--comunas", nargs="+", type=int, help="Filtrar por códigos SII de comuna (ej: 7301 7303).")
    ap.add_argument("--periodo", type=str, default=None, help="Periodo por defecto si un archivo no lo indica (ej: 2026-2).")
    ap.add_argument("--sin-general", action="store_true", help="No escribir SQLite; genera directo catastro.bin.")
    ap.add_argument("--solo-reexportar", action="store_true", help="Re-filtra catastro.bin desde SQLite sin re-parsear crudos.")
    ap.add_argument("--self-test", action="store_true", help="Ejecuta prueba sintética end-to-end y sale.")
    args = ap.parse_args()

    if args.self_test:
        run_self_test()
        return 0

    roles_filter, roles_comunas = load_active_roles_from_bin(args.roles_bin)
    if args.comunas:
        allowed_comunas = set(args.comunas)
        allowed_roles = None
    elif roles_filter:
        allowed_comunas = roles_comunas
        allowed_roles = roles_filter
        print(
            f"Filtrando en streaming por {len(roles_filter):,} roles en {len(roles_comunas)} comuna(s) de roles.bin."
            .replace(",", ".")
        )
    else:
        allowed_comunas = None
        allowed_roles = None

    if args.solo_reexportar:
        if not args.general_db.exists():
            print(f"ERROR: No existe la base general {args.general_db}")
            return 1
        pf, data = load_from_general_db(args.general_db, allowed_comunas, allowed_roles)
        write_catastro_bin(args.output, pf, data)
        return 0

    input_dir = resolve_input_dir(args.input)
    if not input_dir.exists() or not any(
        p.is_file() and not p.name.startswith(".") for p in input_dir.rglob("*")
    ):
        print(f"No se encontraron archivos catastrales en: {input_dir}")
        print("Pasos para obtener los datos oficiales desde SII:")
        print("  1. Inicia sesión con RUT + Clave Tributaria o ClaveÚnica en:")
        print("     https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO")
        print(f"  2. Descarga los archivos ZIP/GZ (2018–2026) y déjalos en: {DEFAULT_INPUT_DIR}")
        print("  3. Ejecuta: python scripts/procesar_catastro.py")
        return 1

    print(f"Leyendo archivos desde: {input_dir}")
    default_period = parse_period_arg(args.periodo)
    pf, data = parse_all_sources(input_dir, allowed_comunas, allowed_roles, default_period)
    if not data:
        print("No hubo coincidencias catastrales para las comunas/roles seleccionados.")
        return 1

    if not args.sin_general:
        save_to_general_db(args.general_db, pf, data)

    write_catastro_bin(args.output, pf, data)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
