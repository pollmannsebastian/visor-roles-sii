#!/usr/bin/env python3
"""
Respaldo y restauración de archivos personales en un repositorio Git PRIVADO separado.

Por qué existe este script:
- El repositorio principal de la aplicación es público y excluye mediante `.gitignore`
  todos los datos personales (`Propiedades.kml`, `cambios_usuario.txt`, `config/comunas.json`).
- Este script sincroniza esos archivos livianos dentro de `data/personal_backup/`
  (que apunta a tu propio repositorio PRIVADO en GitHub, visible solo con tu cuenta).

Uso:
  python scripts/respaldar_datos_privados.py              # Copia, hace commit y push al repo privado
  python scripts/respaldar_datos_privados.py --sin-push   # Solo copia y hace commit local
  python scripts/respaldar_datos_privados.py --restaurar  # Restaura los archivos desde el respaldo a la app
"""

from __future__ import annotations

import argparse
import datetime as dt
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BACKUP_DIR = ROOT / "data" / "personal_backup"

# (ruta relativa en el proyecto, nombre dentro del respaldo privado)
ARCHIVOS_PERSONALES = [
    (Path("data/personal/Propiedades.kml"), "Propiedades.kml"),
    (Path("visor_roles/data/cambios_usuario.txt"), "cambios_usuario.txt"),
    (Path("config/comunas.json"), "comunas.json"),
]


def find_git() -> str:
    found = shutil.which("git")
    if found:
        return found
    for cand in [
        r"C:\Program Files\Git\cmd\git.exe",
        r"C:\Program Files (x86)\Git\cmd\git.exe",
    ]:
        if Path(cand).exists():
            return cand
    raise SystemExit("ERROR: No se encontró `git` instalado en el sistema.")


def run_git(git_exe: str, args: list[str], check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [git_exe, *args],
        cwd=str(BACKUP_DIR),
        text=True,
        capture_output=True,
        check=check,
    )


def restaurar() -> int:
    if not BACKUP_DIR.exists():
        print(f"ERROR: No existe la carpeta de respaldo privado: {BACKUP_DIR}")
        print("Clona primero tu repo privado en esa ruta:")
        print(f'  git clone <URL_DE_TU_REPO_PRIVADO> "{BACKUP_DIR}"')
        return 1

    restaurados = 0
    for rel_dst, src_name in ARCHIVOS_PERSONALES:
        src = BACKUP_DIR / src_name
        if not src.exists():
            continue
        dst = ROOT / rel_dst
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
        print(f"  Restaurado: {src_name} -> {rel_dst}")
        restaurados += 1

    if restaurados == 0:
        print("No se encontraron archivos personales dentro de data/personal_backup/.")
        return 1

    print(f"\nListo ({restaurados} archivos restaurados). Ejecuta `python actualizar_info.py` si necesitas regenerar notas.bin.")
    return 0


def respaldar(do_push: bool, mensaje: str | None) -> int:
    git_exe = find_git()
    BACKUP_DIR.mkdir(parents=True, exist_ok=True)

    copiados = 0
    for rel_src, dst_name in ARCHIVOS_PERSONALES:
        src = ROOT / rel_src
        if not src.exists():
            continue
        dst = BACKUP_DIR / dst_name
        shutil.copy2(src, dst)
        size_kb = dst.stat().st_size / 1024.0
        print(f"  Copiado: {rel_src} -> {dst_name} ({size_kb:.1f} KB)")
        copiados += 1

    if copiados == 0:
        print("No se encontraron archivos personales para respaldar.")
        return 0

    if not (BACKUP_DIR / ".git").exists():
        print("\nAVISO: data/personal_backup/ aún no es un repositorio Git inicializado.")
        print("Inicialízalo o vincula tu repositorio PRIVADO de GitHub para habilitar commits y push.")
        return 0

    run_git(git_exe, ["add", "-A"])
    status = run_git(git_exe, ["status", "--porcelain"], check=False).stdout.strip()
    if not status:
        print("\nSin cambios nuevos desde el último respaldo privado.")
    else:
        msg = mensaje or f"Respaldo personal {dt.datetime.now().strftime('%Y-%m-%d %H:%M')}"
        res = run_git(git_exe, ["commit", "-m", msg], check=False)
        if res.returncode != 0:
            print(res.stdout, res.stderr)
            return res.returncode
        print(f"\nCommit creado en respaldo privado: {msg}")

    if do_push:
        remotes = run_git(git_exe, ["remote"], check=False).stdout.strip()
        if not remotes:
            print("Sin remoto configurado en data/personal_backup/ (commit guardado localmente).")
            return 0
        res = run_git(git_exe, ["push"], check=False)
        if res.returncode != 0:
            print("Error al subir a GitHub:")
            print(res.stdout, res.stderr)
            return res.returncode
        print("Respaldo privado subido correctamente a GitHub.")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Respalda o restaura archivos personales en un repo privado.")
    ap.add_argument("--restaurar", action="store_true", help="Restaura archivos desde data/personal_backup/ al proyecto.")
    ap.add_argument("--sin-push", action="store_true", help="Hace commit local sin ejecutar git push.")
    ap.add_argument("-m", "--mensaje", type=str, default=None, help="Mensaje personalizado de commit.")
    args = ap.parse_args()

    if args.restaurar:
        return restaurar()
    return respaldar(do_push=not args.sin_push, mensaje=args.mensaje)


if __name__ == "__main__":
    sys.exit(main())
