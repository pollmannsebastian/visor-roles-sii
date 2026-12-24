"""CLI unificada V3: `visor-roles export | list-comunas | sync`."""

from __future__ import annotations

import argparse
from pathlib import Path

from visor_roles_etl.config import PROJECT_ROOT
from visor_roles_etl.core.chile import COMUNAS, REGIONS, comunas_by_region
from visor_roles_etl.exporters.excel import export_excel_from_roles_bin
from visor_roles_etl.exporters.kmz import export_kmz_from_roles_bin
from visor_roles_etl.logging_utils import setup_logging


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="visor-roles",
        description="CLI V3 de Visor de Roles Prediales (SII Chile — Cobertura Nacional).",
    )
    parser.add_argument("--verbose", action="store_true")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_ls = sub.add_parser("list-comunas", help="Lista las 16 regiones y comunas de Chile.")
    p_ls.add_argument("--region", help="Filtra por código romano (ej. VII, RM, XVI).")

    p_exp = sub.add_parser("export", help="Exporta predios filtrados desde roles.bin a XLSX, KMZ o KML.")
    p_exp.add_argument("--roles-bin", type=Path, default=PROJECT_ROOT / "visor_roles" / "data" / "roles.bin")
    p_exp.add_argument("--output", type=Path, required=True, help="Archivo destino (.xlsx, .kmz o .kml).")
    p_exp.add_argument("--modo", choices=("poligonos", "puntos"), default="poligonos")
    p_exp.add_argument("--comunas", nargs="+")
    p_exp.add_argument("--destinos", nargs="+")
    p_exp.add_argument("--avaluo-min", type=int, default=0)
    p_exp.add_argument("--area-min-m2", type=float, default=0.0)

    args = parser.parse_args(argv)
    log = setup_logging(verbose=args.verbose)

    if args.cmd == "list-comunas":
        if args.region:
            items = comunas_by_region(args.region)
            log.info(f"[{args.region.upper()}] {len(items)} comunas:")
            log.info("  " + ", ".join(c.sii_code for c in items))
        else:
            for r in REGIONS:
                cnt = sum(1 for c in COMUNAS if c.region == r.roman)
                log.info(f"  [{r.roman:3s}] {r.name:<20s} ({cnt} comunas)")
        return 0

    if args.cmd == "export":
        ext = args.output.suffix.lower()
        com_s = set(args.comunas) if args.comunas else None
        dest_s = set(args.destinos) if args.destinos else None
        if ext == ".xlsx":
            n = export_excel_from_roles_bin(
                args.roles_bin, args.output, comunas=com_s, destinos=dest_s,
                avaluo_min=args.avaluo_min, area_min_m2=args.area_min_m2,
            )
        elif ext in (".kmz", ".kml"):
            n = export_kmz_from_roles_bin(
                args.roles_bin, args.output, mode=args.modo, comunas=com_s, destinos=dest_s,
                avaluo_min=args.avaluo_min, area_min_m2=args.area_min_m2,
            )
        else:
            raise ValueError(f"Formato no soportado '{ext}'. Usa .xlsx, .kmz o .kml.")
        log.info(f"Exportados {n:,} predios -> {args.output}".replace(",", "."))
        return 0

    return 0


if __name__ == "__main__":
    raise SystemExit(main())

