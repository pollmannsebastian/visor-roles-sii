"""
Actualizador todo-en-uno para Visor de Roles Prediales (SII Chile).

Al ejecutarlo:
  1. Descarga (o verifica si están al día) las comunas configuradas desde sii.cl.
  2. Genera visor_roles/data/roles.bin (formato binario ultrarrápido para Rust).
  3. Si existe un KML personal (data/personal/Propiedades.kml o ./Propiedades.kml),
     hace el cruce espacial y actualiza notas.bin + KMZ enriquecido + CSV.
     Si no existe, lo omite automáticamente (ideal para usuarios nuevos de GitHub).
  4. Opcionalmente genera los KMZ completos de polígonos y/o puntos.
  5. Compila el visor nativo en Rust (modo release, auto-detectando MSVC/SDK en Windows).
  6. En Windows, crea o actualiza el acceso directo "Visor de Roles.lnk" con ícono de brújula.

Uso simple:
  python actualizar_info.py

Opciones útiles por consola:
  python actualizar_info.py --comunas PARRAL RETIRO
  python actualizar_info.py --region VII
  python actualizar_info.py --forzar
  python actualizar_info.py --sin-compilar
  python actualizar_info.py --sin-descarga
  python actualizar_info.py --kmz-puntos
  python actualizar_info.py --abrir
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

# ==============================================================================
# CONFIGURACIÓN — se lee desde config/settings.toml o config/comunas.json
# (Si no existen, usa config/comunas.example.json o argumentos CLI.)
# ==============================================================================
sys.path.insert(0, str(Path(__file__).resolve().parent / "src"))
from visor_roles_etl.config import load_settings as _load_settings

_CFG = _load_settings(Path(__file__).resolve().parent)
COMUNAS: list[str] = list(_CFG.comunas)

ARCHIVO_KML_PERSONAL: Path = Path("data/personal/Propiedades.kml")

GENERAR_KMZ_POLIGONOS: bool = _CFG.generar_kmz_poligonos   # Activación opcional (--kmz)
GENERAR_KMZ_PUNTOS: bool = _CFG.generar_kmz_puntos         # Activación opcional (--kmz-puntos)
COMPILAR_RUST: bool = _CFG.compilar_rust                   # Compila visor_roles/target/release/visor_roles.exe
CREAR_ACCESO_DIRECTO: bool = _CFG.crear_acceso_directo     # Crea/actualiza "Visor de Roles.lnk" (Windows)
ABRIR_AL_TERMINAR: bool = _CFG.abrir_al_terminar
# ==============================================================================

ROOT = Path(__file__).resolve().parent
SCRIPTS_DIR = ROOT / "scripts"
VISOR_DIR = ROOT / "visor_roles"
DATA_ZIPS = ROOT / "data" / "sii_zips"
CATASTRO_RAW_DIR = ROOT / "data" / "catastros"
CATASTRO_LEGACY_DIR = ROOT / "data" / "catatros"
CATASTRO_GENERAL_DB = ROOT / "data" / "catastro" / "catastro_general.sqlite"
ICO_PATH = VISOR_DIR / "assets" / "visor_roles.ico"


def banner(paso: int, total: int, titulo: str) -> None:
    print(f"\n[{paso}/{total}] {titulo}")
    print("-" * 64)


def run_py(script_name: str, extra_args: list[str] | None = None) -> bool:
    script = SCRIPTS_DIR / script_name
    if not script.exists():
        print(f"ERROR: No se encontró {script}")
        return False
    cmd = [sys.executable, str(script)] + (extra_args or [])
    res = subprocess.run(cmd, cwd=str(ROOT), check=False)
    return res.returncode == 0


def buscar_kml_personal(ruta_config: Path) -> Path | None:
    candidatos = [
        ruta_config if ruta_config.is_absolute() else ROOT / ruta_config,
        ROOT / "data" / "personal" / "Propiedades.kml",
        ROOT / "Propiedades.kml",
        ROOT / "propiedades.kml",
    ]
    for c in candidatos:
        if c.exists():
            return c
    return None


def preparar_env_rust() -> tuple[dict[str, str], str | None]:
    """Localiza cargo y, en Windows, auto-detecta MSVC + Windows SDK (evita LNK1181)."""
    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.exists():
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"

    cargo_exe = shutil.which("cargo", path=env.get("PATH"))
    if not cargo_exe:
        return env, None

    if sys.platform == "win32":
        msvc_dir: Path | None = None
        vswhere = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / (
            r"Microsoft Visual Studio\Installer\vswhere.exe"
        )
        if vswhere.exists():
            try:
                out = subprocess.check_output(
                    [
                        str(vswhere),
                        "-latest",
                        "-products",
                        "*",
                        "-requires",
                        "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                        "-property",
                        "installationPath",
                    ],
                    text=True,
                    stderr=subprocess.DEVNULL,
                ).strip()
                if out:
                    vc_tools = Path(out) / "VC" / "Tools" / "MSVC"
                    if vc_tools.exists():
                        vers = sorted((d for d in vc_tools.iterdir() if d.is_dir()), reverse=True)
                        if vers:
                            msvc_dir = vers[0]
            except Exception:
                pass

        if msvc_dir is None:
            for base in (Path(r"C:\Program Files (x86)\Microsoft Visual Studio"), Path(r"C:\Program Files\Microsoft Visual Studio")):
                if base.exists():
                    encontrados = sorted(base.glob("*/*/VC/Tools/MSVC/*"), reverse=True)
                    if encontrados:
                        msvc_dir = encontrados[0]
                        break

        sdk_root = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / r"Windows Kits\10"
        sdk_lib_base = sdk_root / "Lib"
        sdk_ver: str | None = None
        if sdk_lib_base.exists():
            vers = sorted((d.name for d in sdk_lib_base.iterdir() if d.is_dir()), reverse=True)
            if vers:
                sdk_ver = vers[0]

        if msvc_dir and sdk_ver:
            env["PATH"] = f"{msvc_dir / 'bin' / 'Hostx64' / 'x64'}{os.pathsep}{env.get('PATH', '')}"
            env["LIB"] = os.pathsep.join([
                str(msvc_dir / "lib" / "x64"),
                str(sdk_root / "Lib" / sdk_ver / "um" / "x64"),
                str(sdk_root / "Lib" / sdk_ver / "ucrt" / "x64"),
            ])
            env["INCLUDE"] = os.pathsep.join([
                str(msvc_dir / "include"),
                str(sdk_root / "Include" / sdk_ver / "ucrt"),
                str(sdk_root / "Include" / sdk_ver / "um"),
                str(sdk_root / "Include" / sdk_ver / "shared"),
            ])
            print(f"MSVC detectado: {msvc_dir.name} | Windows SDK: {sdk_ver}")

    return env, cargo_exe


def compilar_visor_rust() -> bool:
    if not (VISOR_DIR / "Cargo.toml").exists():
        print("AVISO: No se encontró visor_roles/Cargo.toml, se omite compilación.")
        return True

    env, cargo_exe = preparar_env_rust()
    if not cargo_exe:
        print("AVISO: Rust ('cargo') no está instalado en este equipo; se omite compilación.")
        print("       Instálalo desde https://rustup.rs si deseas compilar el visor.")
        return False

    cmd = [cargo_exe, "build", "--release"]
    res = subprocess.run(cmd, cwd=str(VISOR_DIR), env=env, check=False)
    if res.returncode != 0:
        print("AVISO: Falló la compilación (si el visor está abierto, ciérralo y vuelve a ejecutar).")
        return False
    return True


def crear_acceso_directo_windows() -> None:
    if sys.platform != "win32":
        return
    exe = VISOR_DIR / "target" / "release" / "visor_roles.exe"
    if not exe.exists():
        print("AVISO: No existe visor_roles.exe todavía; se omite acceso directo.")
        return
    lnk = ROOT / "Visor de Roles.lnk"
    ps_env = os.environ.copy()
    ps_env["VL_LNK"] = str(lnk)
    ps_env["VL_EXE"] = str(exe)
    ps_env["VL_CWD"] = str(VISOR_DIR)
    ps_env["VL_ICO"] = str(ICO_PATH) if ICO_PATH.exists() else ""
    ps_cmd = (
        "$sh = New-Object -ComObject WScript.Shell; "
        "$s = $sh.CreateShortcut($env:VL_LNK); "
        "$s.TargetPath = $env:VL_EXE; "
        "$s.WorkingDirectory = $env:VL_CWD; "
        "if ($env:VL_ICO) { $s.IconLocation = ($env:VL_ICO + ',0') }; "
        "$s.Description = 'Visor de Roles Prediales (SII Chile)'; "
        "$s.Save();"
    )
    res = subprocess.run(
        ["powershell", "-NoProfile", "-Command", ps_cmd],
        env=ps_env,
        check=False,
        capture_output=True,
        text=True,
    )
    if res.returncode == 0:
        print(f"Acceso directo actualizado: {lnk.name}")
    else:
        print(f"AVISO: No se pudo crear el acceso directo ({res.stderr.strip()})")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Actualiza descargas SII, roles.bin, cruce KML personal, KMZ y compilación Rust."
    )
    parser.add_argument("--comunas", nargs="+", help="Sobrescribe la lista COMUNAS.")
    parser.add_argument("--region", help="Descarga una región completa (ej: VII, RM, XVI).")
    parser.add_argument("--todas", action="store_true", help="Descarga todas las comunas de Chile.")
    parser.add_argument("--forzar", action="store_true", help="Fuerza redescarga aunque esté al día.")
    parser.add_argument("--sin-descarga", action="store_true", help="Omite la descarga desde sii.cl.")
    parser.add_argument("--sin-kml", action="store_true", help="Omite el cruce con Propiedades.kml.")
    parser.add_argument("--sin-catastro", action="store_true", help="Omite el procesamiento de Detalle Catastral.")
    parser.add_argument("--sin-entorno", action="store_true", help="Omite Entorno V2 (Radio Urbano, PRC, Frutales, Humedales).")
    parser.add_argument("--sin-remates", action="store_true", help="Omite la descarga Playwright de Remates TGR.")
    parser.add_argument("--kmz", action="store_true", help="Genera roles_poligonos.kmz (desactivado por defecto en V3).")
    parser.add_argument("--sin-kmz", action="store_true", help="Omite la generación de archivos KMZ.")
    parser.add_argument("--kmz-puntos", action="store_true", help="También genera roles_propiedades.kmz.")
    parser.add_argument("--sin-compilar", action="store_true", help="Omite la compilación de Rust.")
    parser.add_argument("--abrir", action="store_true", help="Abre visor_roles.exe al finalizar.")
    args = parser.parse_args()

    t_inicio = time.perf_counter()
    comunas_activas = args.comunas if args.comunas else COMUNAS
    gen_poly = (GENERAR_KMZ_POLIGONOS or args.kmz) and not args.sin_kmz
    gen_pts = (GENERAR_KMZ_PUNTOS or args.kmz_puntos) and not args.sin_kmz
    compilar = COMPILAR_RUST and not args.sin_compilar
    abrir = ABRIR_AL_TERMINAR or args.abrir
    step_errors: list[str] = []

    total_pasos = 8
    print("=" * 64)
    print("  ACTUALIZAR INFO — Visor de Roles Prediales (SII Chile)")
    print("=" * 64)
    if args.todas:
        print("Comunas objetivo: TODO CHILE (347 comunas)")
    elif args.region:
        print(f"Comunas objetivo: Región {args.region.upper()}")
    else:
        print(f"Comunas objetivo: {', '.join(comunas_activas)}")

    # 1. Descargar desde SII
    banner(1, total_pasos, "Descargar cartografía digital oficial del SII")
    if args.sin_descarga:
        print("Omitido (--sin-descarga).")
    else:
        dl_args: list[str] = ["--salida", str(DATA_ZIPS)]
        if args.todas:
            dl_args.append("--todas")
        elif args.region:
            dl_args.extend(["--region", args.region])
        else:
            dl_args.extend(["--comunas", *comunas_activas])
        if args.forzar:
            dl_args.append("--forzar")
        if not run_py("descargar_sii.py", dl_args):
            print("AVISO: Hubo errores en la descarga; se continuará con los ZIPs locales disponibles.")

    # 2. Exportar binario roles.bin
    banner(2, total_pasos, "Generar binario optimizado (visor_roles/data/roles.bin)")
    if not run_py("exportar_binario.py", ["--input", str(DATA_ZIPS)]):
        print("ERROR: No se pudo generar roles.bin. Abortando.")
        return 1

    # 3. Cruzar con KML personal (solo si existe)
    banner(3, total_pasos, "Cruzar con archivo KML personal (opcional)")
    if args.sin_kml:
        print("Omitido (--sin-kml).")
    else:
        kml_path = buscar_kml_personal(ARCHIVO_KML_PERSONAL)
        if kml_path is None:
            print(
                f"No se encontró KML personal en {ARCHIVO_KML_PERSONAL} — se omite este paso.\n"
                "(Si tienes un KML de Google Earth, déjalo en data/personal/Propiedades.kml.)"
            )
        else:
            print(f"Encontrado: {kml_path}")
            if not run_py("cruzar_propiedades_sii.py"):
                step_errors.append("cruzar_propiedades_sii.py")

    # 4. Procesar Detalle Catastral e Historial (2018–2026) si hay bases locales
    banner(4, total_pasos, "Procesar Detalle Catastral SII (opcional, 2018–2026)")
    if args.sin_catastro:
        print("Omitido (--sin-catastro).")
    else:
        hay_crudos = (
            CATASTRO_RAW_DIR.exists()
            and any(p.is_file() and not p.name.startswith(".") for p in CATASTRO_RAW_DIR.rglob("*"))
        ) or (
            CATASTRO_LEGACY_DIR.exists()
            and any(p.is_file() and not p.name.startswith(".") for p in CATASTRO_LEGACY_DIR.rglob("*"))
        )
        if hay_crudos:
            if not run_py("procesar_catastro.py"):
                step_errors.append("procesar_catastro.py")
        elif CATASTRO_GENERAL_DB.exists():
            print(f"Re-filtrando catastro.bin desde {CATASTRO_GENERAL_DB.name}...")
            if not run_py("procesar_catastro.py", ["--solo-reexportar"]):
                step_errors.append("procesar_catastro.py --solo-reexportar")
        else:
            print(
                "Sin archivos catastrales en data/catastros/ — se omite este paso.\n"
                "(Inicia sesión en sismunInternet6, descarga los ZIP/GZ y déjalos en data/catastros/.)"
            )

    # 5. Entorno V2 (Radio Urbano/PRC, Frutales, Humedales y Remates TGR)
    banner(5, total_pasos, "Actualizar Entorno V2 (Radio Urbano, PRC, Frutales, Humedales, Remates TGR)")
    if args.sin_entorno:
        print("Omitido (--sin-entorno).")
    else:
        if not args.sin_remates:
            try:
                import importlib.util
                if importlib.util.find_spec("playwright") is not None:
                    if not run_py("descargar_remates_tgr.py"):
                        print("AVISO: No se actualizaron remates TGR; se conservará el CSV existente.")
                else:
                    print("AVISO: Playwright no instalado; se omite descarga automática de remates TGR.")
            except Exception as exc:
                print(f"AVISO: No se actualizaron remates TGR ({exc}).")
        env_args = ["--forzar"] if args.forzar else []
        if not run_py("descargar_entorno_v2.py", env_args):
            print("AVISO: No se pudo regenerar entorno_v2.bin (sin red o error en capas públicas).")

    # 6. Generar KMZ opcionales
    banner(6, total_pasos, "Generar archivos KMZ")
    if not gen_poly and not gen_pts:
        print("Omitido.")
    else:
        if gen_poly:
            run_py("generar_kmz_poligonos.py")
        if gen_pts:
            run_py("generar_kmz_roles.py")

    # 7. Compilar Rust
    banner(7, total_pasos, "Compilar visor nativo en Rust (release)")
    if not compilar:
        print("Omitido (--sin-compilar).")
    else:
        if not compilar_visor_rust():
            step_errors.append("compilar_visor_rust")

    # 8. Actualizar acceso directo
    banner(8, total_pasos, "Actualizar acceso directo (Windows)")
    if CREAR_ACCESO_DIRECTO:
        crear_acceso_directo_windows()
    else:
        print("Omitido.")

    dur = time.perf_counter() - t_inicio
    print("\n" + "=" * 64)
    if step_errors:
        print(f"  PROCESO COMPLETADO CON ERRORES ({', '.join(step_errors)}) en {dur:.1f} s")
    else:
        print(f"  PROCESO COMPLETADO en {dur:.1f} s")
    print("=" * 64)

    if abrir and sys.platform == "win32":
        exe = VISOR_DIR / "target" / "release" / "visor_roles.exe"
        if exe.exists():
            print("Abriendo visor_roles.exe...")
            subprocess.Popen([str(exe)], cwd=str(VISOR_DIR))

    return 1 if step_errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
