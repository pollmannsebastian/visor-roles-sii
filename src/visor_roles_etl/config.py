"""Configuración unificada (settings.toml / comunas.json) y rutas del proyecto."""

from __future__ import annotations

import json
import os
import sys
from dataclasses import dataclass, field
from pathlib import Path

try:
    import tomllib  # Python 3.11+
except ImportError:  # pragma: no cover
    tomllib = None  # type: ignore[assignment]


PROJECT_ROOT = Path(__file__).resolve().parents[3]


def resolve_data_root(base_dir: Path | None = None) -> Path:
    """Usa `./data` en modo proyecto/portable y `%LOCALAPPDATA%\\VisorRoles` en instalación Windows."""
    root = base_dir or PROJECT_ROOT
    if (root / "visor_roles" / "data").exists() or (root / "data").exists() or (root / "pyproject.toml").exists():
        return root / "data"
    if sys.platform == "win32":
        local_app = os.environ.get("LOCALAPPDATA")
        if local_app:
            return Path(local_app) / "VisorRoles" / "data"
    return root / "data"


@dataclass(slots=True)
class Settings:
    todo_chile: bool = False
    regiones: list[str] = field(default_factory=list)
    comunas: list[str] = field(default_factory=list)
    generar_kmz_poligonos: bool = False
    generar_kmz_puntos: bool = False
    descargar_entorno: bool = True
    descargar_remates_tgr: bool = False
    remates_ttl_horas: float = 24.0
    compilar_rust: bool = True
    crear_acceso_directo: bool = True
    abrir_al_terminar: bool = False


def load_settings(root: Path | None = None) -> Settings:
    """Carga configuración en orden: `config/settings.toml` -> `config/comunas.json` -> `config/comunas.example.json`."""
    base = root or PROJECT_ROOT
    s = Settings()

    toml_path = base / "config" / "settings.toml"
    if toml_path.exists() and tomllib is not None:
        raw = tomllib.loads(toml_path.read_text(encoding="utf-8"))
        sel = raw.get("seleccion", {})
        opt = raw.get("opciones", {})
        s.todo_chile = bool(sel.get("todo_chile", False))
        s.regiones = [str(x) for x in sel.get("regiones", [])]
        s.comunas = [str(x) for x in sel.get("comunas", [])]
        s.generar_kmz_poligonos = bool(opt.get("generar_kmz_poligonos", False))
        s.generar_kmz_puntos = bool(opt.get("generar_kmz_puntos", False))
        s.descargar_entorno = bool(opt.get("descargar_entorno", True))
        s.descargar_remates_tgr = bool(opt.get("descargar_remates_tgr", False))
        s.remates_ttl_horas = float(opt.get("remates_ttl_horas", 24.0))
        s.compilar_rust = bool(opt.get("compilar_rust", True))
        s.crear_acceso_directo = bool(opt.get("crear_acceso_directo", True))
        s.abrir_al_terminar = bool(opt.get("abrir_al_terminar", False))
        return s

    for rel in ("config/comunas.json", "config/comunas.example.json"):
        p = base / rel
        if p.exists():
            data = json.loads(p.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                s.comunas = [str(x) for x in data.get("comunas", [])]
                s.regiones = [str(x) for x in data.get("regiones", [])]
                s.todo_chile = bool(data.get("todo_chile", False))
            elif isinstance(data, list):
                s.comunas = [str(x) for x in data]
            break
    return s

