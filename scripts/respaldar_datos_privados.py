#!/usr/bin/env python3
"""
Respaldo y restauración de archivos personales en un repositorio Git PRIVADO separado.

Por qué existe este script:
- El repositorio principal de la aplicación es público y excluye mediante `.gitignore`
  todos los datos personales (`Propiedades.kml`, `cambios_usuario.txt`, `config/comunas.json`).
- Este script sincroniza esos archivos livianos dentro de `data/personal_backup/`
  (que apunta a tu propio repositorio PRIVADO en GitHub, visible solo con tu cuenta).

Uso:
  python scripts/respaldar_datos_privados.py              # Sincroniza (merge 3 vías con origin), commit y push
  python scripts/respaldar_datos_privados.py --sin-push   # Sincroniza/merge y commit local sin push
  python scripts/respaldar_datos_privados.py --restaurar  # Restaura los archivos desde el respaldo a la app
"""

from __future__ import annotations

import argparse
import datetime as dt
import shutil
import subprocess
import sys
import tempfile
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


def run_git(
    git_exe: str,
    args: list[str],
    check: bool = True,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [git_exe, *args],
        cwd=str(cwd or BACKUP_DIR),
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        check=check,
    )


def git_show_bytes(git_exe: str, ref: str, filename: str) -> bytes | None:
    res = subprocess.run(
        [git_exe, "show", f"{ref}:{filename}"],
        cwd=str(BACKUP_DIR),
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    return res.stdout


def _dedup_join(values: list[str], sep: str) -> str:
    out: list[str] = []
    seen: set[str] = set()
    for v in values:
        if not v:
            continue
        if v not in seen:
            seen.add(v)
            out.append(v)
    return sep.join(out)


def _merge_field_text(base: str, local: str, remote: str, sep: str | None = None) -> tuple[str, bool]:
    """Merge 3 vías de un campo. Retorna (valor_final, hubo_conflicto)."""
    if local == remote:
        return local, False
    if local == base:
        return remote, False
    if remote == base:
        return local, False
    if sep is not None:
        parts = [p for p in local.split(sep) if p] + [p for p in remote.split(sep) if p]
        return _dedup_join(parts, sep), False
    # Conflicto en campo escalar (name/folder): se preserva local y se avisa
    return local, True


def _parse_cambios(text: str) -> dict:
    """Parsea cambios_usuario.txt preservando todos los registros estructurados."""
    header = "# Visor de Roles - Cambios de usuario (UTF-8)"
    meta: dict[str, tuple[str, str, str, str]] = {}
    geoms: dict[str, str] = {}
    groups: list[dict] = []
    colors: dict[str, tuple[str, str]] = {}
    extras: list[str] = []

    for raw in text.splitlines():
        line = raw.rstrip("\r\n")
        if not line:
            continue
        if line.startswith("#"):
            if header == "# Visor de Roles - Cambios de usuario (UTF-8)":
                header = line
            continue
        parts = line.split("\t")
        kind = parts[0]
        if kind == "META" and len(parts) >= 2:
            rol = parts[1].strip()
            name = parts[2] if len(parts) > 2 else ""
            folder = parts[3] if len(parts) > 3 else ""
            desc = parts[4] if len(parts) > 4 else ""
            links = parts[5] if len(parts) > 5 else ""
            meta[rol] = (name, folder, desc, links)
        elif kind == "GEOM" and len(parts) >= 3:
            geoms[parts[1].strip()] = parts[2]
        elif kind == "GROUP" and len(parts) >= 7:
            try:
                gid = int(parts[1].strip())
            except ValueError:
                extras.append(line)
                continue
            roles = [r.strip() for r in parts[6].split(",") if r.strip()]
            groups.append({
                "id": gid,
                "name": parts[2],
                "folder": parts[3],
                "desc": parts[4],
                "links": parts[5],
                "roles": roles,
            })
        elif kind == "COLOR" and len(parts) >= 4:
            colors[parts[1]] = (parts[2], parts[3])
        else:
            extras.append(line)

    return {
        "header": header,
        "meta": meta,
        "geoms": geoms,
        "groups": groups,
        "colors": colors,
        "extras": extras,
    }


def _merge_meta_tuple(
    rol: str,
    b: tuple[str, str, str, str],
    l: tuple[str, str, str, str],
    r: tuple[str, str, str, str],
    warnings: list[str],
) -> tuple[str, str, str, str]:
    name, c1 = _merge_field_text(b[0], l[0], r[0])
    folder, c2 = _merge_field_text(b[1], l[1], r[1])
    desc, _ = _merge_field_text(b[2], l[2], r[2], sep="\\n")
    links, _ = _merge_field_text(b[3], l[3], r[3], sep="|")
    if c1:
        warnings.append(f"META {rol}: nombre modificado en ambos lados (local='{l[0]}', remoto='{r[0]}'); se mantuvo local.")
    if c2:
        warnings.append(f"META {rol}: carpeta modificada en ambos lados (local='{l[1]}', remoto='{r[1]}'); se mantuvo local.")
    return (name, folder, desc, links)


def _merge_dict_3way(
    base: dict,
    local: dict,
    remote: dict,
    on_both_modified,
) -> dict:
    keys = set(base) | set(local) | set(remote)
    out: dict = {}
    for k in keys:
        in_b = k in base
        in_l = k in local
        in_r = k in remote
        if in_l and in_r:
            if local[k] == remote[k]:
                out[k] = local[k]
            elif in_b and local[k] == base[k]:
                out[k] = remote[k]
            elif in_b and remote[k] == base[k]:
                out[k] = local[k]
            else:
                out[k] = on_both_modified(k, base.get(k), local[k], remote[k])
        elif in_l and not in_r:
            if in_b and local[k] == base[k]:
                # Eliminado en remoto y sin cambios en local
                continue
            out[k] = local[k]
        elif in_r and not in_l:
            if in_b and remote[k] == base[k]:
                # Eliminado en local y sin cambios en remoto
                continue
            out[k] = remote[k]
    return out


def merge_cambios_usuario_3way(
    base_txt: str,
    local_txt: str,
    remote_txt: str,
) -> tuple[str, list[str]]:
    """
    Merge semántico 3 vías para cambios_usuario.txt.
    Ejemplo: base={SA}, local={SA,SP}, remoto={SA,SI} -> resultado={SA,SP,SI}.
    """
    warnings: list[str] = []
    b = _parse_cambios(base_txt)
    l = _parse_cambios(local_txt)
    r = _parse_cambios(remote_txt)

    meta = _merge_dict_3way(
        b["meta"], l["meta"], r["meta"],
        lambda rol, bv, lv, rv: _merge_meta_tuple(rol, bv or ("", "", "", ""), lv, rv, warnings),
    )

    def merge_geom(rol, bv, lv, rv):
        warnings.append(f"GEOM {rol}: geometría editada en ambos lados; se mantuvo local.")
        return lv

    geoms = _merge_dict_3way(b["geoms"], l["geoms"], r["geoms"], merge_geom)

    def merge_color(folder, bv, lv, rv):
        warnings.append(f"COLOR {folder}: color modificado en ambos lados; se mantuvo local.")
        return lv

    colors = _merge_dict_3way(b["colors"], l["colors"], r["colors"], merge_color)

    # GROUP: emparejar por conjunto de roles normalizado (evita duplicados) y renumerar IDs si colisionan
    def grp_key(g: dict) -> frozenset[str]:
        return frozenset(g["roles"])

    b_by_key = {grp_key(g): g for g in b["groups"]}
    l_by_key = {grp_key(g): g for g in l["groups"]}
    r_by_key = {grp_key(g): g for g in r["groups"]}

    def merge_group(k, bg, lg, rg):
        bt = (bg["name"], bg["folder"], bg["desc"], bg["links"]) if bg else ("", "", "", "")
        lt = (lg["name"], lg["folder"], lg["desc"], lg["links"])
        rt = (rg["name"], rg["folder"], rg["desc"], rg["links"])
        name, folder, desc, links = _merge_meta_tuple(f"GROUP#{lg['id']}", bt, lt, rt, warnings)
        roles = list(lg["roles"])
        for role in rg["roles"]:
            if role not in roles:
                roles.append(role)
        return {
            "id": lg["id"],
            "name": name,
            "folder": folder,
            "desc": desc,
            "links": links,
            "roles": roles,
        }

    merged_groups_map = _merge_dict_3way(b_by_key, l_by_key, r_by_key, merge_group)
    # Resolver colisiones de ID si dos PCs crearon grupos distintos con el mismo ID
    used_ids: set[int] = set()
    ordered_groups = sorted(merged_groups_map.values(), key=lambda g: (g["id"], ",".join(g["roles"])))
    next_id = max((g["id"] for g in ordered_groups), default=0) + 1
    for g in ordered_groups:
        if g["id"] in used_ids:
            old_id = g["id"]
            g["id"] = next_id
            next_id += 1
            warnings.append(f"GROUP #{old_id}: colisión de ID con otro grupo; renumerado a #{g['id']} para conservar ambos.")
        used_ids.add(g["id"])

    # Extras (líneas no reconocidas): unión preservando orden
    extras: list[str] = []
    seen_extras: set[str] = set()
    for src_extras in (l["extras"], r["extras"]):
        for line in src_extras:
            if line not in seen_extras:
                seen_extras.add(line)
                extras.append(line)

    lines: list[str] = [l["header"] or r["header"] or b["header"]]
    def _rol_sort_key(rol: str) -> tuple[tuple[int, int | str], ...]:
        return tuple((0, int(p)) if p.isdigit() else (1, p) for p in rol.split("-"))
    for rol in sorted(meta, key=_rol_sort_key):
        name, folder, desc, links = meta[rol]
        lines.append(f"META\t{rol}\t{name}\t{folder}\t{desc}\t{links}")
    for rol in sorted(geoms, key=_rol_sort_key):
        lines.append(f"GEOM\t{rol}\t{geoms[rol]}")
    for g in sorted(ordered_groups, key=lambda x: x["id"]):
        roles_str = ",".join(g["roles"])
        lines.append(f"GROUP\t{g['id']}\t{g['name']}\t{g['folder']}\t{g['desc']}\t{g['links']}\t{roles_str}")
    for folder in sorted(colors):
        stroke, fill = colors[folder]
        lines.append(f"COLOR\t{folder}\t{stroke}\t{fill}")
    lines.extend(extras)

    return "\n".join(lines) + "\n", warnings


def merge_text_file_3way(
    git_exe: str,
    base_bytes: bytes,
    local_bytes: bytes,
    remote_bytes: bytes,
) -> tuple[bytes | None, bool]:
    """Usa `git merge-file` para combinar archivos de texto (KML/JSON) en 3 vías."""
    if local_bytes == remote_bytes:
        return local_bytes, True
    if local_bytes == base_bytes:
        return remote_bytes, True
    if remote_bytes == base_bytes:
        return local_bytes, True

    with tempfile.TemporaryDirectory() as td:
        p_local = Path(td) / "local"
        p_base = Path(td) / "base"
        p_remote = Path(td) / "remote"
        p_local.write_bytes(local_bytes)
        p_base.write_bytes(base_bytes)
        p_remote.write_bytes(remote_bytes)
        res = subprocess.run(
            [git_exe, "merge-file", "-p", str(p_local), str(p_base), str(p_remote)],
            capture_output=True,
            check=False,
        )
        if res.returncode == 0:
            return res.stdout, True
        return None, False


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


def _current_branch(git_exe: str) -> str:
    res = run_git(git_exe, ["rev-parse", "--abbrev-ref", "HEAD"], check=False)
    name = res.stdout.strip()
    return name if name and name != "HEAD" else "main"


def respaldar(do_push: bool, mensaje: str | None, sin_fetch: bool = False) -> int:
    git_exe = find_git()
    BACKUP_DIR.mkdir(parents=True, exist_ok=True)

    # 1. Leer archivos locales del proyecto EN MEMORIA (sin pisar BACKUP_DIR todavía)
    local_files: dict[str, tuple[Path, bytes]] = {}
    for rel_src, dst_name in ARCHIVOS_PERSONALES:
        src = ROOT / rel_src
        if src.exists():
            local_files[dst_name] = (src, src.read_bytes())

    if not local_files:
        print("No se encontraron archivos personales para respaldar.")
        return 0

    if not (BACKUP_DIR / ".git").exists():
        for dst_name, (src, data) in local_files.items():
            dst = BACKUP_DIR / dst_name
            dst.write_bytes(data)
            print(f"  Copiado: {src.relative_to(ROOT)} -> {dst_name} ({len(data)/1024.0:.1f} KB)")
        print("\nAVISO: data/personal_backup/ aún no es un repositorio Git inicializado.")
        print("Inicialízalo o vincula tu repositorio PRIVADO de GitHub para habilitar commits y push.")
        return 0

    branch = _current_branch(git_exe)
    remotes = run_git(git_exe, ["remote"], check=False).stdout.strip()
    remote_ref = f"origin/{branch}"
    remote_ahead = False
    merge_base = ""

    # 2. Consultar cambios remotos ANTES de commitear (merge 3 vías)
    if remotes and not sin_fetch:
        fetch = run_git(git_exe, ["fetch", "origin", branch], check=False)
        if fetch.returncode != 0:
            print("AVISO: No se pudo hacer fetch desde origin:")
            print(fetch.stderr.strip())
            if do_push:
                print("Abortado para evitar sobrescribir cambios remotos.")
                return fetch.returncode
        else:
            head_sha = run_git(git_exe, ["rev-parse", "HEAD"], check=False).stdout.strip()
            rem_sha = run_git(git_exe, ["rev-parse", remote_ref], check=False).stdout.strip()
            if rem_sha and head_sha and rem_sha != head_sha:
                mb = run_git(git_exe, ["merge-base", "HEAD", remote_ref], check=False).stdout.strip()
                if mb:
                    merge_base = mb
                    # Verificar si remoto tiene commits que HEAD aún no tiene
                    if mb != rem_sha:
                        remote_ahead = True

    # 3. Combinar archivos locales y remotos (3 vías) si hay commits nuevos en origin
    merged_bytes: dict[str, bytes] = {}
    all_warnings: list[str] = []
    if remote_ahead:
        print(f"Detectados cambios nuevos en {remote_ref} (base {merge_base[:7]}). Ejecutando merge 3 vías...")
        for dst_name, (src, local_data) in local_files.items():
            base_data = git_show_bytes(git_exe, merge_base, dst_name)
            rem_data = git_show_bytes(git_exe, remote_ref, dst_name)
            if rem_data is None:
                merged_bytes[dst_name] = local_data
                continue
            if base_data is None:
                base_data = b""

            if dst_name == "cambios_usuario.txt":
                merged_txt, warns = merge_cambios_usuario_3way(
                    base_data.decode("utf-8", errors="replace"),
                    local_data.decode("utf-8", errors="replace"),
                    rem_data.decode("utf-8", errors="replace"),
                )
                merged_bytes[dst_name] = merged_txt.encode("utf-8")
                all_warnings.extend(warns)
                print(f"  Merge 3 vías (semántico): {dst_name}")
            else:
                result, ok = merge_text_file_3way(git_exe, base_data, local_data, rem_data)
                if not ok or result is None:
                    print(f"ERROR: Conflicto no resoluble automáticamente en {dst_name}.")
                    print("No se modificó ningún archivo remoto ni local. Resuélvelo manualmente.")
                    return 2
                merged_bytes[dst_name] = result
                print(f"  Merge 3 vías (texto): {dst_name}")

        # Avanzar o preparar merge commit sin perder el historial de ningún lado
        is_ancestor = run_git(git_exe, ["merge-base", "--is-ancestor", "HEAD", remote_ref], check=False).returncode == 0
        if is_ancestor:
            run_git(git_exe, ["merge", "--ff-only", remote_ref])
        else:
            # Inicia merge sin commit para que HEAD + remote_ref queden como padres del nuevo commit
            run_git(git_exe, ["merge", "--no-commit", "--no-ff", remote_ref], check=False)
    else:
        for dst_name, (_, local_data) in local_files.items():
            merged_bytes[dst_name] = local_data

    # 4. Escribir archivos combinados en BACKUP_DIR y actualizar también la app local
    for dst_name, data in merged_bytes.items():
        dst = BACKUP_DIR / dst_name
        dst.write_bytes(data)
        print(f"  Guardado: {dst_name} ({len(data)/1024.0:.1f} KB)")

    if remote_ahead:
        # Asegurar que también traigamos archivos nuevos que solo existían en remoto
        for rel_src, dst_name in ARCHIVOS_PERSONALES:
            src_backup = BACKUP_DIR / dst_name
            dst_app = ROOT / rel_src
            if src_backup.exists():
                dst_app.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src_backup, dst_app)
        print("  Archivos locales del proyecto actualizados con el resultado combinado.")

    for w in all_warnings:
        print(f"  AVISO: {w}")

    # 5. Stage y commit (incluyendo merge commit si hubo divergencia)
    run_git(git_exe, ["add", "-A"])
    status = run_git(git_exe, ["status", "--porcelain"], check=False).stdout.strip()
    merge_head = (BACKUP_DIR / ".git" / "MERGE_HEAD").exists()
    if not status and not merge_head:
        print("\nSin cambios nuevos desde el último respaldo privado.")
    else:
        default_prefix = "Respaldo personal (merge)" if remote_ahead else "Respaldo personal"
        msg = mensaje or f"{default_prefix} {dt.datetime.now().strftime('%Y-%m-%d %H:%M')}"
        res = run_git(git_exe, ["commit", "-m", msg], check=False)
        if res.returncode != 0:
            print(res.stdout, res.stderr)
            return res.returncode
        print(f"\nCommit creado en respaldo privado: {msg}")

    if do_push:
        if not remotes:
            print("Sin remoto configurado en data/personal_backup/ (commit guardado localmente).")
            return 0
        res = run_git(git_exe, ["push", "origin", branch], check=False)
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
    ap.add_argument("--sin-fetch", action="store_true", help="No consulta cambios remotos antes de commitear.")
    ap.add_argument("-m", "--mensaje", type=str, default=None, help="Mensaje personalizado de commit.")
    args = ap.parse_args()

    if args.restaurar:
        return restaurar()
    return respaldar(do_push=not args.sin_push, mensaje=args.mensaje, sin_fetch=args.sin_fetch)


if __name__ == "__main__":
    sys.exit(main())
