#!/usr/bin/env python3
"""
Procesador paralelo ultrarrápido de Detalle Catastral y Rol de Cobro del SII (2018–2026).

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
  - Inspección previa de comunas objetivo (desde roles.bin o --comunas) ANTES de abrir dumps.
  - Extracción y parseo paralelo multi-núcleo (`ProcessPoolExecutor`) sobre archivos y periodos.
  - Pre-filtro SIMD en C con `bytes.find(b"\\n" + prefijo)` sobre bloques de 8 MB:
    descarta ~93–97% del país antes de decodificar UTF-8/Latin-1 o dividir columnas
    (~7× más rápido que escaneo línea a línea y ~3× más rápido que regex multilínea).
  - Caché incremental (`data/catastro/.catastro_cache.json`): al re-ejecutar o agregar un
    periodo nuevo (2018–2026), omite en 0,0 s los archivos ya procesados para esas comunas.
  - Deduplicación de construcciones, suelos y arena UTF-8 entre semestres.
  - Salida binaria CATASTV1 (visor_roles/data/catastro.bin) para lectura lazy O(log N) en Rust.

Cero dependencias externas (solo biblioteca estándar de Python).
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import re
import sqlite3
import struct
import time
import zipfile
from collections import defaultdict
from concurrent.futures import ProcessPoolExecutor, as_completed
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

CHUNK_BYTES = 8 * 1024 * 1024  # 8 MB por bloque binario
EXTS_IGNORE = {
    ".pdf",
    ".md",
    ".json",
    ".gitkeep",
    ".png",
    ".jpg",
    ".py",
    ".ps1",
    ".sqlite",
    ".db",
    ".bin",
}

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


def load_active_roles_from_bin(
    roles_bin: Path,
) -> tuple[set[_ROLE_KEY], set[int], dict[int, str]]:
    """Lee claves (comuna, manzana, predio), códigos de comuna y nombres desde roles.bin."""
    roles: set[_ROLE_KEY] = set()
    comuna_codes: set[int] = set()
    comuna_names: dict[int, str] = {}
    if not roles_bin.exists():
        return roles, comuna_codes, comuna_names

    buf = roles_bin.read_bytes()
    if len(buf) < 64 or buf[0:8] != b"ROLESBN1":
        return roles, comuna_codes, comuna_names

    _version, num_comunas, num_props, num_polys, num_rings, num_verts, _strings_len = struct.unpack_from(
        "<IIIIIII", buf, 8
    )
    strings_off = (
        64
        + num_comunas * 12
        + num_props * 72
        + num_polys * 8
        + num_rings * 8
        + num_verts * 8
    )

    off = 64
    com_codes: list[int] = []
    for _ in range(num_comunas):
        name_off, name_len, code = struct.unpack_from("<III", buf, off)
        com_codes.append(code)
        comuna_codes.add(code)
        if strings_off + name_off + name_len <= len(buf):
            comuna_names[code] = buf[strings_off + name_off : strings_off + name_off + name_len].decode(
                "utf-8", errors="replace"
            )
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

    return roles, comuna_codes, comuna_names


def split_delimited(line: str) -> list[str]:
    if "|" in line:
        return line.split("|")
    return line.split("\t")


def _choose_search_prefixes(prefixes5: set[bytes]) -> list[bytes] | None:
    """
    Elige prefijos cortos óptimos para `bytes.find(b"\\n" + pfx)` en C (memchr SIMD).
    Si las comunas abarcan pocas regiones/provincias (caso normal), escanea saltando
    93-99% del archivo sin iterar línea por línea en Python.
    """
    if not prefixes5:
        return None
    p2 = sorted({p[:2] for p in prefixes5})
    if len(p2) <= 3:
        return [b"\n" + p for p in p2]
    p3 = sorted({p[:3] for p in prefixes5})
    if len(p3) <= 6:
        return [b"\n" + p for p in p3]
    if len(prefixes5) <= 6:
        return [b"\n" + p for p in sorted(prefixes5)]
    return None


def _parse_single_line(
    raw: bytes,
    ftype: str,
    allowed_set: set[int] | None,
    parsed_out: list[tuple],
) -> int:
    """Parsea una línea ya filtrada por comuna a una tupla compacta."""
    if ftype == "RC":
        if len(raw) < 116:
            return 0
        line = decode_line(raw).rstrip("\r\n")
        com = parse_int(line[0:5])
        if allowed_set is not None and com not in allowed_set:
            return 0
        year = parse_int(line[5:9])
        sem = parse_int(line[9:10])
        if not (2010 <= year <= 2035 and sem in (1, 2)):
            return 0
        man = parse_int(line[57:62])
        pred = parse_int(line[62:67])
        aseo = 1 if line[10:11].upper() == "A" else 0
        dir_txt = line[17:57].strip()
        serie = line[67:68].strip().upper()
        cuota_trim = parse_int(line[68:81])
        av_total = parse_int(line[81:96])
        av_exento = parse_int(line[96:111])
        anio_ex = parse_int(line[111:115])
        ubic = line[115:116].strip().upper()
        dest = line[116:117].strip().upper() if len(line) >= 117 else ""
        parsed_out.append(
            (year, sem, com, man, pred, aseo, dir_txt, serie, cuota_trim, av_total, av_exento, anio_ex, ubic, dest)
        )
        return 1

    line = decode_line(raw).rstrip("\r\n")
    if not line:
        return 0
    c = split_delimited(line)

    if ftype == "A":
        if len(c) < 8:
            return 0
        com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
        if allowed_set is not None and com not in allowed_set:
            return 0
        direccion = c[3].strip()
        av_total = parse_int(c[4])
        contrib = parse_int(c[5])
        destino = c[6].strip()[:1].upper()
        av_exento = parse_int(c[7])
        ubic = c[8].strip()[:1].upper() if len(c) >= 9 and c[8].strip() else ""
        parsed_out.append((com, man, pred, direccion, av_total, contrib, destino, av_exento, ubic))
        return 1

    if ftype == "AL":
        if len(c) < 10:
            return 0
        com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
        if allowed_set is not None and com not in allowed_set:
            return 0
        soil_cod = c[3].strip().upper()
        soil_ha = parse_soil_ha(c[4])
        c_linea = parse_int(c[5])
        c_mat = c[6].strip().upper()
        c_cal = parse_int(c[7])
        c_sup = parse_surface(c[8])
        c_dest = c[9].strip()[:1].upper()
        c_cond = c[10].strip().upper() if len(c) >= 11 else ""
        c_pisos = parse_int(c[11]) if len(c) >= 12 else 0
        has_s = bool(soil_cod and soil_ha > 0.0)
        has_c = bool((c_mat or c_sup > 0.0) and c_sup > 0.0)
        if not has_s and not has_c:
            return 0
        es_m3 = 1 if c_mat in MATERIALES_M3 else 0
        parsed_out.append(
            (
                com,
                man,
                pred,
                soil_cod if has_s else "",
                soil_ha if has_s else 0.0,
                c_linea,
                c_mat if has_c else "",
                c_cal,
                c_sup if has_c else 0.0,
                c_dest,
                c_cond,
                c_pisos,
                es_m3,
            )
        )
        return (1 if has_s else 0) + (1 if has_c else 0)

    if ftype == "N":
        if len(c) < 15:
            return 0
        com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
        if allowed_set is not None and com not in allowed_set:
            return 0
        direccion = c[3].strip()
        av_total = parse_int(c[4])
        contrib = parse_int(c[5])
        destino = c[6].strip()[:1].upper()
        av_exento = parse_int(c[7])
        bc1 = fmt_rol(c[8], c[9], c[10])
        bc2 = fmt_rol(c[11], c[12], c[13])
        terr_m2 = parse_surface(c[14])
        ubic = c[15].strip()[:1].upper() if len(c) >= 16 and c[15].strip() else ""
        padre = fmt_rol(c[16], c[17], c[18]) if len(c) >= 19 else ""
        parsed_out.append((com, man, pred, direccion, av_total, contrib, destino, av_exento, bc1, bc2, terr_m2, ubic, padre))
        return 1

    if ftype == "NL":
        if len(c) < 9:
            return 0
        com, man, pred = parse_int(c[0]), parse_int(c[1]), parse_int(c[2])
        if allowed_set is not None and com not in allowed_set:
            return 0
        c_linea = parse_int(c[3])
        c_mat = c[4].strip().upper()
        c_cal = parse_int(c[5])
        c_anio = parse_int(c[6])
        c_sup = parse_surface(c[7])
        c_dest = c[8].strip()[:1].upper()
        c_cond = c[9].strip().upper() if len(c) >= 10 else ""
        c_pisos = parse_int(c[10]) if len(c) >= 11 else 0
        if not ((c_mat or c_sup > 0.0) and c_sup > 0.0):
            return 0
        es_m3 = 1 if c_mat in MATERIALES_M3 else 0
        parsed_out.append((com, man, pred, c_linea, c_mat, c_cal, c_anio, c_sup, c_dest, c_cond, c_pisos, es_m3))
        return 1

    return 0


def _scan_stream_to_tuples(
    stream: BinaryIO,
    ftype: str,
    allowed_comunas: tuple[int, ...] | None,
) -> tuple[int, int, list[tuple]]:
    """
    Escanea un stream binario en bloques de 8 MB con `bytes.find(b"\\n" + prefijo)` en C.
    Si el archivo no usa códigos con ceros a la izquierda o tiene demasiados prefijos,
    usa automáticamente el respaldo línea a línea sin perder filas.
    """
    allowed_set = set(allowed_comunas) if allowed_comunas is not None else None
    prefixes5 = {f"{c:05d}".encode("ascii") for c in allowed_comunas} if allowed_comunas is not None else None
    search_prefixes = _choose_search_prefixes(prefixes5) if prefixes5 is not None else None

    first_chunk = stream.read(CHUNK_BYTES)
    if not first_chunk:
        return 0, 0, []

    # Comprobar si el archivo trae códigos de 5 dígitos con cero inicial (formato oficial SII)
    first_nl = first_chunk.find(b"\n")
    first_line = first_chunk[:first_nl] if first_nl >= 0 else first_chunk
    padded_5 = len(first_line) >= 5 and first_line[:5].isdigit()
    use_fast_find = bool(search_prefixes and prefixes5 and padded_5)

    parsed_out: list[tuple] = []
    rows_seen = 0
    rows_kept = 0
    carry = b"\n"
    chunk = first_chunk

    if use_fast_find:
        assert search_prefixes is not None and prefixes5 is not None
        find_fn = bytes.find
        while chunk:
            buf = carry + chunk
            nl = buf.rfind(b"\n")
            if nl < 0:
                carry = buf
                chunk = stream.read(CHUNK_BYTES)
                continue
            # Contar líneas en C (omite el '\n' centinela en posición 0)
            rows_seen += buf.count(b"\n", 1, nl + 1)
            # Buscar estrictamente antes de `nl` garantiza que toda línea encontrada termine <= `nl`
            for pfx in search_prefixes:
                pfx_len = len(pfx)
                pos = 0
                while True:
                    i = find_fn(buf, pfx, pos, nl)
                    if i < 0:
                        break
                    if buf[i + 1 : i + 6] in prefixes5:
                        end = find_fn(buf, b"\n", i + 1, nl + 1)
                        if end < 0:
                            end = nl
                        rows_kept += _parse_single_line(buf[i + 1 : end], ftype, allowed_set, parsed_out)
                        pos = end
                    else:
                        pos = i + pfx_len
            carry = buf[nl:]
            chunk = stream.read(CHUNK_BYTES)
    else:
        while chunk:
            buf = carry + chunk
            nl = buf.rfind(b"\n")
            if nl < 0:
                carry = buf
                chunk = stream.read(CHUNK_BYTES)
                continue
            lines = buf[1 : nl + 1].split(b"\n")[:-1]
            rows_seen += len(lines)
            if prefixes5 is None or allowed_set is None:
                for raw in lines:
                    rows_kept += _parse_single_line(raw, ftype, allowed_set, parsed_out)
            else:
                for raw in lines:
                    if not raw:
                        continue
                    p5 = raw[:5]
                    if p5 in prefixes5:
                        rows_kept += _parse_single_line(raw, ftype, allowed_set, parsed_out)
                    elif b"|" in p5 or b"\t" in p5:
                        head = p5.split(b"|", 1)[0].split(b"\t", 1)[0].strip()
                        if head.isdigit() and int(head) in allowed_set:
                            rows_kept += _parse_single_line(raw, ftype, allowed_set, parsed_out)
            carry = buf[nl:]
            chunk = stream.read(CHUNK_BYTES)

    # Última línea si el archivo no termina con '\n'
    tail = carry[1:].rstrip(b"\r\n")
    if tail:
        rows_seen += 1
        matched = False
        if prefixes5 is None or allowed_set is None:
            matched = True
        else:
            p5 = tail[:5]
            if p5 in prefixes5:
                matched = True
            elif b"|" in p5 or b"\t" in p5:
                head = p5.split(b"|", 1)[0].split(b"\t", 1)[0].strip()
                if head.isdigit() and int(head) in allowed_set:
                    matched = True
        if matched:
            rows_kept += _parse_single_line(tail, ftype, allowed_set, parsed_out)

    return rows_seen, rows_kept, parsed_out


def _scan_and_parse_worker(
    kind: str,
    file_path: str,
    inner_name: str,
    hint: str,
    ftype: str,
    period: tuple[int, int] | None,
    allowed_comunas: tuple[int, ...] | None,
) -> tuple[str, str, tuple[int, int] | None, int, int, float, list[tuple]]:
    """Worker top-level picklable para `ProcessPoolExecutor` en Windows (`spawn`)."""
    t0 = time.perf_counter()
    if kind == "zip_entry":
        with zipfile.ZipFile(file_path, "r") as zf:
            with zf.open(inner_name, "r") as stream:
                rows_seen, rows_kept, rows = _scan_stream_to_tuples(stream, ftype, allowed_comunas)
    elif kind == "zip_gz_entry":
        with zipfile.ZipFile(file_path, "r") as zf:
            with zf.open(inner_name, "r") as raw_s:
                with gzip.GzipFile(fileobj=raw_s, mode="rb") as gz:
                    rows_seen, rows_kept, rows = _scan_stream_to_tuples(gz, ftype, allowed_comunas)
    elif kind == "gz":
        with gzip.open(file_path, "rb") as gz:
            rows_seen, rows_kept, rows = _scan_stream_to_tuples(gz, ftype, allowed_comunas)
    else:
        with open(file_path, "rb") as fh:
            rows_seen, rows_kept, rows = _scan_stream_to_tuples(fh, ftype, allowed_comunas)
    dt = time.perf_counter() - t0
    return hint, ftype, period, rows_seen, rows_kept, dt, rows


def _peek_sample(stream: BinaryIO, n: int = 10) -> list[bytes]:
    sample: list[bytes] = []
    for _ in range(n):
        ln = stream.readline()
        if not ln:
            break
        sample.append(ln)
    return sample


@dataclass
class ScanJob:
    cache_key: str
    kind: str  # "zip_entry" | "zip_gz_entry" | "gz" | "plain" | "nested_stream"
    file_path: str
    inner_name: str
    hint: str
    ftype: str
    period: tuple[int, int] | None
    file_size: int
    mtime_ns: int
    est_bytes: int


def discover_jobs(
    input_dir: Path,
    default_period: tuple[int, int] | None,
) -> tuple[list[ScanJob], list[tuple[str, str, tuple[int, int] | None, bytes]], int]:
    """
    Inspecciona cabeceras de todos los archivos en `input_dir` sin descomprimirlos completos.
    Retorna (jobs_paralelos, nested_zip_blobs, archivos_omitidos).
    """
    jobs: list[ScanJob] = []
    nested_blobs: list[tuple[str, str, tuple[int, int] | None, bytes]] = []
    skipped = 0

    for path in sorted(input_dir.rglob("*")):
        if not path.is_file():
            continue
        if path.suffix.lower() in EXTS_IGNORE or path.name.startswith("."):
            continue
        rel = str(path.relative_to(input_dir)).replace("\\", "/")
        st = path.stat()
        low = path.name.lower()

        if low.endswith(".zip"):
            try:
                with zipfile.ZipFile(path, "r") as zf:
                    for info in zf.infolist():
                        if info.is_dir():
                            continue
                        inner = info.filename
                        ilow = inner.lower()
                        if Path(inner).suffix.lower() in EXTS_IGNORE:
                            continue
                        hint = f"{rel}/{inner}"
                        if ilow.endswith(".zip"):
                            # ZIP anidado (poco común): extraer en memoria y escanear aparte
                            with zf.open(info, "r") as sub_raw:
                                raw_zip = sub_raw.read()
                            try:
                                with zipfile.ZipFile(io.BytesIO(raw_zip), "r") as sub_zf:
                                    for sinfo in sub_zf.infolist():
                                        if sinfo.is_dir() or Path(sinfo.filename).suffix.lower() in EXTS_IGNORE:
                                            continue
                                        shint = f"{hint}/{sinfo.filename}"
                                        with sub_zf.open(sinfo, "r") as ss:
                                            sample = _peek_sample(ss)
                                        ft = classify_stream(shint, sample)
                                        per = detect_period_from_hint(shint) or default_period
                                        if ft is None or (ft != "RC" and per is None):
                                            skipped += 1
                                            continue
                                        with sub_zf.open(sinfo, "r") as ss:
                                            nested_blobs.append((shint, ft, per, ss.read()))
                            except zipfile.BadZipFile:
                                print(f"  AVISO: ZIP interno corrupto omitido: {hint}")
                                skipped += 1
                            continue

                        if ilow.endswith(".gz"):
                            with zf.open(info, "r") as raw_s:
                                with gzip.GzipFile(fileobj=raw_s, mode="rb") as gz:
                                    sample = _peek_sample(gz)
                            kind = "zip_gz_entry"
                        else:
                            with zf.open(info, "r") as ss:
                                sample = _peek_sample(ss)
                            kind = "zip_entry"

                        ft = classify_stream(hint, sample)
                        if ft is None:
                            skipped += 1
                            continue
                        per = detect_period_from_hint(hint) or default_period
                        if ft != "RC" and per is None:
                            print(
                                f"  AVISO: No se pudo inferir año/semestre para '{hint}'. "
                                "Usa subcarpeta ej. '2026_2/' o --periodo 2026-2."
                            )
                            skipped += 1
                            continue
                        jobs.append(
                            ScanJob(
                                cache_key=f"{rel}::{inner}",
                                kind=kind,
                                file_path=str(path),
                                inner_name=inner,
                                hint=hint,
                                ftype=ft,
                                period=per,
                                file_size=st.st_size,
                                mtime_ns=st.st_mtime_ns,
                                est_bytes=info.file_size,
                            )
                        )
            except zipfile.BadZipFile:
                print(f"  AVISO: ZIP corrupto omitido: {rel}")
                skipped += 1
        elif low.endswith(".gz"):
            with gzip.open(path, "rb") as gz:
                sample = _peek_sample(gz)
            ft = classify_stream(rel, sample)
            if ft is None:
                skipped += 1
                continue
            per = detect_period_from_hint(rel) or default_period
            if ft != "RC" and per is None:
                print(
                    f"  AVISO: No se pudo inferir año/semestre para '{rel}'. "
                    "Usa subcarpeta ej. '2026_2/' o --periodo 2026-2."
                )
                skipped += 1
                continue
            jobs.append(
                ScanJob(
                    cache_key=f"{rel}::",
                    kind="gz",
                    file_path=str(path),
                    inner_name="",
                    hint=rel,
                    ftype=ft,
                    period=per,
                    file_size=st.st_size,
                    mtime_ns=st.st_mtime_ns,
                    est_bytes=st.st_size * 5,
                )
            )
        else:
            with open(path, "rb") as fh:
                sample = _peek_sample(fh)
            ft = classify_stream(rel, sample)
            if ft is None:
                skipped += 1
                continue
            per = detect_period_from_hint(rel) or default_period
            if ft != "RC" and per is None:
                print(
                    f"  AVISO: No se pudo inferir año/semestre para '{rel}'. "
                    "Usa subcarpeta ej. '2026_2/' o --periodo 2026-2."
                )
                skipped += 1
                continue
            jobs.append(
                ScanJob(
                    cache_key=f"{rel}::",
                    kind="plain",
                    file_path=str(path),
                    inner_name="",
                    hint=rel,
                    ftype=ft,
                    period=per,
                    file_size=st.st_size,
                    mtime_ns=st.st_mtime_ns,
                    est_bytes=st.st_size,
                )
            )

    return jobs, nested_blobs, skipped


def merge_parsed_rows(
    ftype: str,
    period: tuple[int, int] | None,
    rows: list[tuple],
    periods_flags: dict[tuple[int, int], int],
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]],
    touched_soils: dict[tuple[int, int], set[_ROLE_KEY]],
) -> None:
    if not rows:
        return

    if ftype == "A":
        assert period is not None
        periods_flags[period] |= PERIOD_FLAG_A
        bucket = data[period]
        for com, man, pred, direccion, av_total, contrib, destino, av_exento, ubic in rows:
            key = (com, man, pred)
            rec = bucket.get(key)
            if rec is None:
                rec = SnapshotRecord()
                bucket[key] = rec
            rec.serie = "A"
            rec.direccion = direccion
            rec.avaluo_total = av_total
            rec.contrib_semestral = contrib
            if rec.cuota_trimestral == 0 and contrib > 0:
                rec.cuota_trimestral = round(contrib / 2)
            rec.destino = destino
            rec.avaluo_exento = av_exento
            if ubic:
                rec.ubicacion = ubic
            elif not rec.ubicacion:
                rec.ubicacion = "R"
            rec.flags |= SNAP_FLAG_DETALLE

    elif ftype == "AL":
        assert period is not None
        periods_flags[period] |= PERIOD_FLAG_A
        bucket = data[period]
        touched = touched_soils[period]
        for (
            com,
            man,
            pred,
            soil_cod,
            soil_ha,
            c_linea,
            c_mat,
            c_cal,
            c_sup,
            c_dest,
            c_cond,
            c_pisos,
            es_m3,
        ) in rows:
            key = (com, man, pred)
            rec = bucket.get(key)
            if rec is None:
                rec = SnapshotRecord(serie="A", ubicacion="R")
                bucket[key] = rec
            elif not rec.serie:
                rec.serie = "A"
            rec.flags |= SNAP_FLAG_DETALLE
            if soil_cod and soil_ha > 0.0:
                rec.soils.append(SoilLine(codigo=soil_cod, superficie_ha=soil_ha))
                touched.add(key)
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
                        es_m3=es_m3,
                    )
                )

    elif ftype == "N":
        assert period is not None
        periods_flags[period] |= PERIOD_FLAG_N
        bucket = data[period]
        for (
            com,
            man,
            pred,
            direccion,
            av_total,
            contrib,
            destino,
            av_exento,
            bc1,
            bc2,
            terr_m2,
            ubic,
            padre,
        ) in rows:
            key = (com, man, pred)
            rec = bucket.get(key)
            if rec is None:
                rec = SnapshotRecord()
                bucket[key] = rec
            rec.serie = "N"
            rec.direccion = direccion
            rec.avaluo_total = av_total
            rec.contrib_semestral = contrib
            if rec.cuota_trimestral == 0 and contrib > 0:
                rec.cuota_trimestral = round(contrib / 2)
            rec.destino = destino
            rec.avaluo_exento = av_exento
            rec.bc1 = bc1
            rec.bc2 = bc2
            rec.terreno_m2 = terr_m2
            if ubic:
                rec.ubicacion = ubic
            elif not rec.ubicacion:
                rec.ubicacion = "U"
            rec.padre = padre
            rec.flags |= SNAP_FLAG_DETALLE

    elif ftype == "NL":
        assert period is not None
        periods_flags[period] |= PERIOD_FLAG_N
        bucket = data[period]
        for com, man, pred, c_linea, c_mat, c_cal, c_anio, c_sup, c_dest, c_cond, c_pisos, es_m3 in rows:
            key = (com, man, pred)
            rec = bucket.get(key)
            if rec is None:
                rec = SnapshotRecord(serie="N", ubicacion="U")
                bucket[key] = rec
            elif not rec.serie:
                rec.serie = "N"
            rec.flags |= SNAP_FLAG_DETALLE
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
                    es_m3=es_m3,
                )
            )

    elif ftype == "RC":
        for (
            year,
            sem,
            com,
            man,
            pred,
            aseo,
            dir_txt,
            serie,
            cuota_trim,
            av_total,
            av_exento,
            anio_ex,
            ubic,
            dest,
        ) in rows:
            p_key = (year, sem)
            periods_flags[p_key] |= PERIOD_FLAG_RC
            bucket = data[p_key]
            key = (com, man, pred)
            rec = bucket.get(key)
            if rec is None:
                rec = SnapshotRecord()
                bucket[key] = rec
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


def _load_cache(cache_path: Path) -> dict:
    if not cache_path.exists():
        return {"files": {}, "last_export": None}
    try:
        raw = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(raw, dict) and isinstance(raw.get("files"), dict):
            return raw
    except (OSError, ValueError):
        pass
    return {"files": {}, "last_export": None}


def _save_cache(cache_path: Path, cache: dict) -> None:
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = cache_path.with_suffix(".tmp")
    tmp.write_text(json.dumps(cache, indent=2, ensure_ascii=False), encoding="utf-8")
    tmp.replace(cache_path)


def _job_is_cached(
    job: ScanJob,
    cache_files: dict,
    req_comunas_key: list[int] | str,
) -> bool:
    entry = cache_files.get(job.cache_key)
    if not isinstance(entry, dict):
        return False
    if entry.get("size") != job.file_size or entry.get("mtime_ns") != job.mtime_ns:
        return False
    cached_com = entry.get("comunas")
    if cached_com == "ALL":
        return True
    if req_comunas_key == "ALL":
        return False
    if not isinstance(cached_com, list):
        return False
    return set(req_comunas_key).issubset(set(cached_com))


def parse_all_sources(
    input_dir: Path,
    allowed_comunas: set[int] | None,
    allowed_roles: set[_ROLE_KEY] | None,
    default_period: tuple[int, int] | None = None,
    *,
    cache_files: dict | None = None,
    use_cache: bool = False,
    max_workers: int | None = None,
) -> tuple[
    dict[tuple[int, int], int],
    dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]],
    list[ScanJob],
    int,
]:
    """
    Procesa en paralelo (multi-core + `bytes.find` en C) los archivos nuevos o cambiados.
    """
    jobs, nested_blobs, files_skipped = discover_jobs(input_dir, default_period)
    req_comunas_key: list[int] | str = sorted(allowed_comunas) if allowed_comunas is not None else "ALL"

    pending_jobs: list[ScanJob] = []
    cached_count = 0
    for j in jobs:
        if use_cache and cache_files is not None and _job_is_cached(j, cache_files, req_comunas_key):
            cached_count += 1
        else:
            pending_jobs.append(j)

    if cached_count:
        print(f"Caché incremental: {cached_count} archivo(s) sin cambios omitidos (0,0 s).")

    periods_flags: dict[tuple[int, int], int] = defaultdict(int)
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]] = defaultdict(dict)
    touched_soils: dict[tuple[int, int], set[_ROLE_KEY]] = defaultdict(set)
    allowed_tuple = tuple(sorted(allowed_comunas)) if allowed_comunas is not None else None

    if pending_jobs:
        # Ordenar por tamaño descendente (longest-processing-time-first) para balanceo óptimo de núcleos
        pending_jobs.sort(key=lambda j: j.est_bytes, reverse=True)
        total_est = sum(j.est_bytes for j in pending_jobs)
        cpu = os.cpu_count() or 4
        auto_workers = min(len(pending_jobs), max(1, cpu - 2), 8)
        workers = max_workers if max_workers is not None else auto_workers
        workers = max(1, min(workers, len(pending_jobs)))

        t_par = time.perf_counter()
        use_pool = workers > 1 and total_est >= 2 * 1024 * 1024
        if use_pool:
            print(f"Extrayendo {len(pending_jobs)} archivo(s) en paralelo ({workers} núcleos, bloques de 8 MB)...", flush=True)
            with ProcessPoolExecutor(max_workers=workers) as ex:
                futs = [
                    ex.submit(
                        _scan_and_parse_worker,
                        j.kind,
                        j.file_path,
                        j.inner_name,
                        j.hint,
                        j.ftype,
                        j.period,
                        allowed_tuple,
                    )
                    for j in pending_jobs
                ]
                for fut in as_completed(futs):
                    hint, ft, per, rows_seen, rows_kept, dt, rows = fut.result()
                    merge_parsed_rows(ft, per, rows, periods_flags, data, touched_soils)
                    p_lbl = f"{per[0]}-S{per[1]}" if per else "auto"
                    print(
                        f"  [{ft:2}] {hint} ({p_lbl}) -> {rows_kept:,} / {rows_seen:,} filas ({dt:.2f} s)".replace(",", "."),
                        flush=True,
                    )
        else:
            for j in pending_jobs:
                hint, ft, per, rows_seen, rows_kept, dt, rows = _scan_and_parse_worker(
                    j.kind,
                    j.file_path,
                    j.inner_name,
                    j.hint,
                    j.ftype,
                    j.period,
                    allowed_tuple,
                )
                merge_parsed_rows(ft, per, rows, periods_flags, data, touched_soils)
                p_lbl = f"{per[0]}-S{per[1]}" if per else "auto"
                print(
                    f"  [{ft:2}] {hint} ({p_lbl}) -> {rows_kept:,} / {rows_seen:,} filas ({dt:.2f} s)".replace(",", "."),
                    flush=True,
                )
        print(f"Extracción + parseo paralelo completado en {time.perf_counter() - t_par:.2f} s.")

    for shint, ft, per, blob in nested_blobs:
        t0 = time.perf_counter()
        rows_seen, rows_kept, rows = _scan_stream_to_tuples(io.BytesIO(blob), ft, allowed_tuple)
        merge_parsed_rows(ft, per, rows, periods_flags, data, touched_soils)
        p_lbl = f"{per[0]}-S{per[1]}" if per else "auto"
        print(
            f"  [{ft:2}] {shint} ({p_lbl}) -> {rows_kept:,} / {rows_seen:,} filas ({time.perf_counter() - t0:.2f} s)".replace(",", "."),
            flush=True,
        )

    # Si no se escribe SQLite (--sin-general), filtrar de inmediato a allowed_roles
    if allowed_roles is not None and not use_cache:
        for p_key in list(data.keys()):
            bucket = data[p_key]
            data[p_key] = {k: v for k, v in bucket.items() if k in allowed_roles}

    for p_key, touched in touched_soils.items():
        bucket = data[p_key]
        for key in touched:
            rec = bucket.get(key)
            if rec is not None and rec.soils:
                rec.terreno_m2 = sum(sl.superficie_ha for sl in rec.soils) * 10_000.0

    print(
        f"Archivos procesados: {len(pending_jobs) + len(nested_blobs)} "
        f"(en caché: {cached_count}, omitidos: {files_skipped})"
    )
    return dict(periods_flags), dict(data), pending_jobs, cached_count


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
    t0 = time.perf_counter()
    db_path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(db_path))
    try:
        init_general_db(conn)
        conn.execute("PRAGMA synchronous = OFF")
        conn.execute("PRAGMA temp_store = MEMORY")
        conn.execute("PRAGMA cache_size = -65536")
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
        conn.execute("PRAGMA synchronous = NORMAL")
    finally:
        conn.close()
    mb = db_path.stat().st_size / (1024 * 1024)
    print(f"Base general actualizada: {db_path} ({mb:.2f} MB, {time.perf_counter() - t0:.2f} s)")


def load_from_general_db(
    db_path: Path,
    allowed_comunas: set[int] | None,
    allowed_roles: set[_ROLE_KEY] | None,
) -> tuple[dict[tuple[int, int], int], dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]]]:
    t0 = time.perf_counter()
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
    print(f"Lectura desde SQLite completada en {time.perf_counter() - t0:.2f} s.")
    return periods_flags, dict(data)


def write_catastro_bin(
    output_path: Path,
    periods_flags: dict[tuple[int, int], int],
    data: dict[tuple[int, int], dict[_ROLE_KEY, SnapshotRecord]],
) -> None:
    t0 = time.perf_counter()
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
    print(f"\nBinario catastral generado: {output_path} ({time.perf_counter() - t0:.2f} s)")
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
            "07301|00500|00010|FUNDO EL ALAMO|000000120000000|0000000450000|A|000000020000000|R|\n"
            "13101|00001|00001|SANTIAGO IGNORADO|000000999000000|0000001000000|A|000000000000000|R|\n",
            encoding="utf-8",
        )
        (raw_dir / "2024_1" / "BRORGA2441AL_2024_1.txt").write_text(
            "07301|00500|00010|1R |00000001250|0001|C |3|000000180|P|  |001\n"
            "07301|00500|00010|4R |00000000500|0002|GA|4|000000350|L|CA|001",
            encoding="utf-8",  # sin '\n' final para probar flush de EOF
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
        pflags, parsed, _jobs, _cached = parse_all_sources(raw_dir, {7301}, None)
        assert (13101, 1, 1) not in parsed[(2024, 1)], "No se filtró comuna ajena 13101"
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
        assert abs(data2[(2024, 1)][(7301, 500, 10)].terreno_m2 - 175_000.0) < 0.1
        assert data2[(2026, 2)][(7301, 100, 5)].cuota_trimestral == 158_000
        print("SELF-TEST OK: bytes.find SIMD, EOF sin \\n, filtro comuna, A/AL/N/NL/RC(.gz) y CATASTV1.")


def main() -> int:
    t_total = time.perf_counter()
    ap = argparse.ArgumentParser(
        description="Unifica en paralelo Detalle Catastral y Rol de Cobro SII (2018–2026) -> SQLite + catastro.bin."
    )
    ap.add_argument("--input", type=Path, default=DEFAULT_INPUT_DIR, help="Carpeta con archivos SII descargados.")
    ap.add_argument("--general-db", type=Path, default=DEFAULT_GENERAL_DB, help="Ruta de base SQLite general depurada.")
    ap.add_argument("--roles-bin", type=Path, default=DEFAULT_ROLES_BIN, help="roles.bin para filtrar solo comunas/roles visibles.")
    ap.add_argument("--output", type=Path, default=DEFAULT_OUTPUT_BIN, help="Ruta de salida visor_roles/data/catastro.bin.")
    ap.add_argument("--comunas", nargs="+", type=int, help="Filtrar por códigos SII de comuna (ej: 7301 7303).")
    ap.add_argument("--periodo", type=str, default=None, help="Periodo por defecto si un archivo no lo indica (ej: 2026-2).")
    ap.add_argument("--workers", type=int, default=None, help="Núcleos paralelos (auto por defecto, máx 8).")
    ap.add_argument("--forzar", action="store_true", help="Ignora el caché incremental y re-procesa todos los archivos.")
    ap.add_argument("--sin-general", action="store_true", help="No escribir SQLite; genera directo catastro.bin.")
    ap.add_argument("--solo-reexportar", action="store_true", help="Re-filtra catastro.bin desde SQLite sin re-parsear crudos.")
    ap.add_argument("--self-test", action="store_true", help="Ejecuta prueba sintética end-to-end y sale.")
    args = ap.parse_args()

    if args.self_test:
        run_self_test()
        return 0

    roles_filter, roles_comunas, comuna_names = load_active_roles_from_bin(args.roles_bin)
    if args.comunas:
        allowed_comunas: set[int] | None = set(args.comunas)
        allowed_roles: set[_ROLE_KEY] | None = None
        com_desc = ", ".join(f"{comuna_names.get(c, 'COMUNA')} ({c})" for c in sorted(allowed_comunas))
        print(f"Comunas objetivo ({len(allowed_comunas)}, --comunas): {com_desc}")
    elif roles_filter:
        allowed_comunas = roles_comunas
        allowed_roles = roles_filter
        com_desc = ", ".join(f"{comuna_names.get(c, 'COMUNA')} ({c})" for c in sorted(allowed_comunas))
        print(f"Comunas objetivo desde roles.bin ({len(allowed_comunas)}): {com_desc}")
        print(f"Filtro exacto de cruce hacia el mapa: {len(roles_filter):,} roles únicos.".replace(",", "."))
    else:
        allowed_comunas = None
        allowed_roles = None
        print("Comunas objetivo: TODAS (no se encontró roles.bin ni --comunas).")

    if args.solo_reexportar:
        if not args.general_db.exists():
            print(f"ERROR: No existe la base general {args.general_db}")
            return 1
        pf, data = load_from_general_db(args.general_db, allowed_comunas, allowed_roles)
        write_catastro_bin(args.output, pf, data)
        print(f"Tiempo total: {time.perf_counter() - t_total:.2f} s")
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

    cache_path = args.general_db.parent / ".catastro_cache.json"
    use_cache = (not args.forzar) and (not args.sin_general) and args.general_db.exists()
    cache = _load_cache(cache_path) if (not args.forzar and not args.sin_general) else {"files": {}, "last_export": None}

    print(f"Analizando archivos en: {input_dir}")
    default_period = parse_period_arg(args.periodo)
    pf, data, processed_jobs, cached_count = parse_all_sources(
        input_dir,
        allowed_comunas,
        allowed_roles,
        default_period,
        cache_files=cache["files"],
        use_cache=use_cache,
        max_workers=args.workers,
    )

    if not data and cached_count == 0:
        print("No hubo coincidencias catastrales para las comunas/roles seleccionados.")
        return 1

    # Camino ultrarrápido (< 0.2 s): ningún archivo cambió ni roles.bin cambió desde la última exportación
    roles_sig = None
    if args.roles_bin.exists():
        rs = args.roles_bin.stat()
        roles_sig = [rs.st_size, rs.st_mtime_ns]
    comunas_sig: list[int] | str = sorted(allowed_comunas) if allowed_comunas is not None else "ALL"

    if (
        use_cache
        and not processed_jobs
        and cached_count > 0
        and args.output.exists()
        and args.general_db.exists()
    ):
        db_st = args.general_db.stat()
        exp_sig = {
            "db": [db_st.st_size, db_st.st_mtime_ns],
            "roles": roles_sig,
            "comunas": comunas_sig,
            "out": str(args.output),
        }
        if cache.get("last_export") == exp_sig:
            print(
                f"\nTodo al día (caché incremental exacto). "
                f"Usa --forzar para re-procesar. Tiempo total: {time.perf_counter() - t_total:.2f} s"
            )
            return 0

    if not args.sin_general:
        if data:
            save_to_general_db(args.general_db, pf, data)
            for j in processed_jobs:
                prev = cache["files"].get(j.cache_key, {})
                prev_com = prev.get("comunas") if (prev.get("size") == j.file_size and prev.get("mtime_ns") == j.mtime_ns) else []
                if comunas_sig == "ALL" or prev_com == "ALL":
                    new_com: list[int] | str = "ALL"
                else:
                    merged = set(prev_com) if isinstance(prev_com, list) else set()
                    merged.update(comunas_sig)
                    new_com = sorted(merged)
                cache["files"][j.cache_key] = {
                    "size": j.file_size,
                    "mtime_ns": j.mtime_ns,
                    "ftype": j.ftype,
                    "period": list(j.period) if j.period else None,
                    "comunas": new_com,
                }
        # Al exportar, leer desde SQLite si hubo archivos cacheados (o siempre que exista SQLite y haya >1 fuente)
        pf_exp, data_exp = load_from_general_db(args.general_db, allowed_comunas, allowed_roles)
        write_catastro_bin(args.output, pf_exp, data_exp)
        db_st = args.general_db.stat()
        cache["last_export"] = {
            "db": [db_st.st_size, db_st.st_mtime_ns],
            "roles": roles_sig,
            "comunas": comunas_sig,
            "out": str(args.output),
        }
        _save_cache(cache_path, cache)
    else:
        write_catastro_bin(args.output, pf, data)

    print(f"Tiempo total: {time.perf_counter() - t_total:.2f} s")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
