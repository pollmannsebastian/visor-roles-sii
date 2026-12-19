"""
Descargador / scraper oficial de Cartografía Digital del Servicio de Impuestos Internos (SII).

Fuente oficial:
  https://www.sii.cl/servicios_online/1048-cartografia_digital-.html
  Catálogo JS: https://www.sii.cl/servicios_online/js/funciones_comunas.js
  Descarga:    https://www.sii.cl/servicios_online/download_cd/{REGION}_{COMUNA}.zip

Características:
  - Cero librerías externas (solo biblioteca estándar de Python).
  - Consulta dinámicamente el catálogo oficial de regiones y comunas del SII.
  - Descarga incremental inteligente (verifica HEAD: ETag / Last-Modified / Content-Length).
  - Escritura atómica (.part) + validación de integridad ZIP (testzip).
  - Concurrencia respetuosa (máx. 3 descargas simultáneas por defecto).
  - Opción --build para regenerar visor_roles/data/roles.bin al terminar.

Uso rápido:
  python scripts/descargar_sii.py                  # Descarga COMUNAS_INTERES
  python scripts/descargar_sii.py --build          # Descarga y actualiza roles.bin
  python scripts/descargar_sii.py --listar VII     # Lista las comunas de la Región VII
  python scripts/descargar_sii.py --region VII     # Descarga toda la Región del Maule
  python scripts/descargar_sii.py --comunas PARRAL RETIRO
  python scripts/descargar_sii.py --todas          # Descarga todo Chile (346 comunas)
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

# ==============================================================================
# CONFIGURACIÓN: agrega o quita aquí las comunas que te interesen
# (acepta tildes, ñ, espacios o formato completo como "VII_PARRAL" / "RM_SANTIAGO")
# ==============================================================================
COMUNAS_INTERES: list[str] = [
    "COLBUN",
    "LINARES",
    "LONGAVI",
]

# Rutas del proyecto
PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUTPUT_DIR = PROJECT_ROOT / "data" / "sii_zips"
CACHE_FILE_NAME = ".sii_cache.json"

# Endpoints oficiales del SII
SII_BASE_URL = "https://www.sii.cl/servicios_online/"
SII_CATALOG_JS_URL = SII_BASE_URL + "js/funciones_comunas.js"
SII_DOWNLOAD_PREFIX = SII_BASE_URL + "download_cd/"

USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
)

REGION_ROMAN = {
    1: "I",
    2: "II",
    3: "III",
    4: "IV",
    5: "V",
    6: "VI",
    7: "VII",
    8: "VIII",
    9: "IX",
    10: "X",
    11: "XI",
    12: "XII",
    13: "RM",
    14: "XIV",
    15: "XV",
    16: "XVI",
}

REGION_NAMES = {
    "XV": "Arica y Parinacota",
    "I": "Tarapacá",
    "II": "Antofagasta",
    "III": "Atacama",
    "IV": "Coquimbo",
    "V": "Valparaíso",
    "RM": "Metropolitana",
    "VI": "O'Higgins",
    "VII": "Maule",
    "XVI": "Ñuble",
    "VIII": "Biobío",
    "IX": "La Araucanía",
    "XIV": "Los Ríos",
    "X": "Los Lagos",
    "XI": "Aysén",
    "XII": "Magallanes",
}


def normalizar_comuna_sii(nombre: str) -> str:
    """
    Replica exactamente la normalización usada por el SII en funciones_comunas.js
    (mayúsculas, sin tildes, Ñ -> N, espacios -> _, sin acento grave).
    """
    reemplazos = str.maketrans(
        "áéíóúÁÉÍÓÚñÑ`",
        "AEIOUAEIOUNN ",
    )
    txt = nombre.strip().translate(reemplazos).upper()
    txt = re.sub(r"\s+", "_", txt)
    txt = re.sub(r"_+", "_", txt).strip("_")
    return txt


def obtener_catalogo_sii(timeout: int = 30, reintentos: int = 3) -> dict[str, list[tuple[str, str]]]:
    """
    Descarga y parsea funciones_comunas.js del SII (con reintentos ante timeouts TLS).
    Retorna: { "VII": [("Colbún", "VII_COLBUN"), ...], ... }
    """
    ultimo_err: Exception | None = None
    js = ""
    for intento in range(1, reintentos + 1):
        try:
            req = urllib.request.Request(SII_CATALOG_JS_URL, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                js = resp.read().decode("utf-8", "replace")
            break
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            ultimo_err = exc
            if intento < reintentos:
                espera = 2 * intento
                print(f"  Reintentando catálogo SII en {espera}s ({exc})...")
                time.sleep(espera)
    if not js:
        raise RuntimeError(f"No se pudo conectar al catálogo SII tras {reintentos} intentos: {ultimo_err}")

    match = re.search(r"var\s+comunas\s*=\s*\[(.*?)\];", js, flags=re.DOTALL)
    if not match:
        raise RuntimeError(
            "No se pudo parsear la lista de comunas en funciones_comunas.js del SII."
        )

    cadenas = re.findall(r'"([^"]*)"', match.group(1))
    catalogo: dict[str, list[tuple[str, str]]] = {}

    for reg_num in range(1, min(len(cadenas), 17)):
        roman = REGION_ROMAN.get(reg_num)
        if not roman:
            continue
        raw_list = cadenas[reg_num]
        items: list[tuple[str, str]] = []
        for nombre_orig in raw_list.split(","):
            nombre_limpio = nombre_orig.strip()
            if not nombre_limpio:
                continue
            code = f"{roman}_{normalizar_comuna_sii(nombre_limpio)}"
            items.append((nombre_limpio, code))
        items.sort(key=lambda t: t[1])
        catalogo[roman] = items

    return catalogo


def resolver_seleccion(
    catalogo: dict[str, list[tuple[str, str]]],
    comunas_pedidas: list[str],
    region_filtro: str | None,
    todas: bool,
) -> list[tuple[str, str]]:
    """Resuelve nombres flexibles de comunas contra el catálogo oficial del SII."""
    todos_items = [it for items in catalogo.values() for it in items]

    if todas:
        return sorted(todos_items, key=lambda t: t[1])

    if region_filtro:
        reg = region_filtro.strip().upper()
        if reg not in catalogo:
            validas = ", ".join(sorted(catalogo.keys()))
            raise ValueError(f"Región '{region_filtro}' no válida. Opciones: {validas}")
        return catalogo[reg]

    por_code = {code: (orig, code) for orig, code in todos_items}
    por_nombre: dict[str, list[tuple[str, str]]] = {}
    for orig, code in todos_items:
        solo_nom = code.split("_", 1)[1]
        por_nombre.setdefault(solo_nom, []).append((orig, code))

    resultado: list[tuple[str, str]] = []
    vistos: set[str] = set()
    no_encontradas: list[str] = []

    for pedido in comunas_pedidas:
        norm = normalizar_comuna_sii(pedido)
        if norm in por_code:
            item = por_code[norm]
            if item[1] not in vistos:
                resultado.append(item)
                vistos.add(item[1])
            continue
        if norm in por_nombre:
            coincidencias = por_nombre[norm]
            if len(coincidencias) > 1:
                print(
                    f"AVISO: '{pedido}' coincide en varias regiones: "
                    f"{[c[1] for c in coincidencias]}. Usa el prefijo (ej. VII_...).",
                    file=sys.stderr,
                )
            for item in coincidencias:
                if item[1] not in vistos:
                    resultado.append(item)
                    vistos.add(item[1])
            continue
        no_encontradas.append(pedido)

    if no_encontradas:
        raise ValueError(
            f"Comuna(s) no encontradas en el catálogo SII: {', '.join(no_encontradas)}"
        )
    return resultado


def cargar_cache(output_dir: Path) -> dict[str, dict[str, str]]:
    cache_path = output_dir / CACHE_FILE_NAME
    if cache_path.exists():
        try:
            return json.loads(cache_path.read_text(encoding="utf-8"))
        except Exception:
            return {}
    return {}


def guardar_cache(output_dir: Path, cache: dict[str, dict[str, str]]) -> None:
    cache_path = output_dir / CACHE_FILE_NAME
    cache_path.write_text(json.dumps(cache, indent=2, ensure_ascii=False), encoding="utf-8")


def consultar_head(url: str, timeout: int = 30, reintentos: int = 3) -> tuple[dict[str, str] | None, str]:
    """
    Consulta HEAD con reintentos ante timeouts SSL/red.
    Retorna: (meta_dict_o_None, estado) donde estado es 'OK', 'NO_EXISTE' o 'ERROR_RED: ...'
    """
    ultimo_err = ""
    for intento in range(1, reintentos + 1):
        req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": USER_AGENT})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                if resp.status != 200:
                    return None, "NO_EXISTE"
                return {
                    "etag": resp.headers.get("ETag", ""),
                    "last_modified": resp.headers.get("Last-Modified", ""),
                    "content_length": resp.headers.get("Content-Length", ""),
                }, "OK"
        except urllib.error.HTTPError as exc:
            if exc.code in (404, 410):
                return None, "NO_EXISTE"
            ultimo_err = f"HTTP {exc.code}"
            if intento < reintentos:
                time.sleep(2 * intento)
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            ultimo_err = str(exc)
            if intento < reintentos:
                time.sleep(2 * intento)
    return None, f"ERROR_RED ({ultimo_err})"


def descargar_uno(
    nombre_orig: str,
    code: str,
    output_dir: Path,
    meta_cache: dict[str, str],
    forzar: bool,
    timeout: int = 90,
    reintentos: int = 3,
) -> tuple[str, str, dict[str, str] | None]:
    """
    Descarga un archivo {code}.zip de forma atómica, con reintentos y validación de integridad.
    Retorna: (code, estado_legible, nueva_metadata_o_None)
    """
    url = f"{SII_DOWNLOAD_PREFIX}{code}.zip"
    destino = output_dir / f"{code}.zip"
    temp = output_dir / f"{code}.zip.part"

    head, head_estado = consultar_head(url, timeout=30, reintentos=reintentos)
    if head is None:
        if head_estado == "NO_EXISTE":
            return code, "NO_DISPONIBLE", None
        # Si SII dio timeout pero ya tenemos copia local válida, conservarla sin abortar
        if destino.exists() and destino.stat().st_size > 0:
            mb = destino.stat().st_size / (1024 * 1024)
            return code, f"MANTENIDO_LOCAL ({mb:.2f} MB; {head_estado})", None
        return code, head_estado, None

    if not forzar and destino.exists() and destino.stat().st_size > 0:
        local_size = str(destino.stat().st_size)
        sin_cambio_meta = (
            head["etag"] and head["etag"] == meta_cache.get("etag")
        ) or (
            head["last_modified"]
            and head["last_modified"] == meta_cache.get("last_modified")
            and head["content_length"] == local_size
        ) or (
            not head["etag"]
            and not head["last_modified"]
            and head["content_length"]
            and head["content_length"] == local_size
        )
        if sin_cambio_meta:
            return code, f"AL_DIA ({destino.stat().st_size / (1024 * 1024):.2f} MB)", head

    ultimo_err: Exception | None = None
    for intento in range(1, reintentos + 1):
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                if resp.status != 200:
                    return code, f"HTTP_{resp.status}", None
                with open(temp, "wb") as f:
                    while True:
                        chunk = resp.read(65536)
                        if not chunk:
                            break
                        f.write(chunk)

            # Validar integridad ZIP antes de reemplazar el archivo definitivo
            with zipfile.ZipFile(temp, "r") as zf:
                corrupto = zf.testzip()
                if corrupto is not None:
                    temp.unlink(missing_ok=True)
                    return code, f"ZIP_CORRUPTO ({corrupto})", None

            temp.replace(destino)
            mb = destino.stat().st_size / (1024 * 1024)
            return code, f"DESCARGADO ({nombre_orig}, {mb:.2f} MB)", head
        except Exception as exc:
            temp.unlink(missing_ok=True)
            ultimo_err = exc
            if intento < reintentos:
                time.sleep(2 * intento)

    if destino.exists() and destino.stat().st_size > 0:
        mb = destino.stat().st_size / (1024 * 1024)
        return code, f"MANTENIDO_LOCAL ({mb:.2f} MB; {ultimo_err})", None
    return code, f"ERROR ({ultimo_err})", None


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Descarga cartografía digital vigente por comuna desde el SII."
    )
    parser.add_argument(
        "--comunas",
        nargs="+",
        help="Sobrescribe COMUNAS_INTERES (ej: --comunas PARRAL RETIRO).",
    )
    parser.add_argument(
        "--config",
        type=Path,
        help="Archivo JSON con lista de comunas (ver config/comunas.example.json).",
    )
    parser.add_argument("--region", help="Descarga todas las comunas de una región (ej: VII, RM, XVI).")
    parser.add_argument("--todas", action="store_true", help="Descarga todas las comunas de Chile.")
    parser.add_argument(
        "--listar",
        nargs="?",
        const="ALL",
        help="Lista comunas disponibles (opcional: código de región, ej: --listar VII).",
    )
    parser.add_argument(
        "--salida",
        type=Path,
        default=DEFAULT_OUTPUT_DIR,
        help=f"Carpeta destino (por defecto: {DEFAULT_OUTPUT_DIR}).",
    )
    parser.add_argument("--forzar", action="store_true", help="Vuelve a descargar aunque esté al día.")
    parser.add_argument("--workers", type=int, default=2, help="Descargas simultáneas (default: 2).")
    parser.add_argument(
        "--build",
        action="store_true",
        help="Al terminar, ejecuta scripts/exportar_binario.py para actualizar roles.bin.",
    )
    args = parser.parse_args()

    print("Consultando catálogo oficial de comunas en sii.cl...")
    catalogo = obtener_catalogo_sii()
    total_cat = sum(len(v) for v in catalogo.values())
    print(f"  -> {total_cat} comunas en {len(catalogo)} regiones.\n")

    if args.listar is not None:
        filtro = args.listar.strip().upper()
        for reg in sorted(catalogo.keys(), key=lambda r: list(REGION_NAMES.keys()).index(r) if r in REGION_NAMES else 99):
            if filtro != "ALL" and reg != filtro:
                continue
            print(f"[{reg}] {REGION_NAMES.get(reg, reg)} ({len(catalogo[reg])} comunas):")
            print("  " + ", ".join(code for _, code in catalogo[reg]))
        return 0

    comunas_lista = COMUNAS_INTERES
    if args.config:
        cfg = json.loads(args.config.read_text(encoding="utf-8"))
        if isinstance(cfg, dict) and "comunas" in cfg:
            comunas_lista = cfg["comunas"]
        elif isinstance(cfg, list):
            comunas_lista = cfg
    if args.comunas:
        comunas_lista = args.comunas

    objetivos = resolver_seleccion(catalogo, comunas_lista, args.region, args.todas)
    if not objetivos:
        print("No hay comunas seleccionadas.")
        return 0

    args.salida.mkdir(parents=True, exist_ok=True)
    cache = cargar_cache(args.salida)
    workers = max(1, min(args.workers, 6))

    print(f"Procesando {len(objetivos)} comuna(s) -> {args.salida} (workers={workers})")
    descargadas = 0
    al_dia = 0
    errores = 0

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futuros = {
            ex.submit(
                descargar_uno,
                orig,
                code,
                args.salida,
                cache.get(code, {}),
                args.forzar,
            ): code
            for orig, code in objetivos
        }
        for fut in concurrent.futures.as_completed(futuros):
            code = futuros[fut]
            try:
                code, estado, nueva_meta = fut.result()
            except Exception as exc:
                estado, nueva_meta = f"ERROR ({exc})", None
            print(f"  {code}: {estado}")
            if nueva_meta is not None:
                cache[code] = nueva_meta
            if estado.startswith("DESCARGADO"):
                descargadas += 1
            elif estado.startswith("AL_DIA") or estado.startswith("MANTENIDO_LOCAL"):
                al_dia += 1
            else:
                errores += 1

    guardar_cache(args.salida, cache)
    print(f"\nResumen: {descargadas} descargada(s), {al_dia} al día, {errores} error(es)/no disponible(s).")

    if args.build:
        exporter = PROJECT_ROOT / "scripts" / "exportar_binario.py"
        print(f"\nEjecutando {exporter.name}...")
        res = subprocess.run([sys.executable, str(exporter)], check=False)
        return res.returncode

    return 0 if errores == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
