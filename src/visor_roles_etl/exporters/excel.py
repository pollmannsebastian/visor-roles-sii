"""Exportador Excel (`.xlsx`) filtrado desde `roles.bin` con hoja de detalle y hoja de resumen."""

from __future__ import annotations

from collections import defaultdict
from pathlib import Path

from visor_roles_etl.core.chile import region_for_sii_code
from visor_roles_etl.core.formats import read_roles_bin
from visor_roles_etl.core.xlsx import XlsxSheet, write_xlsx
from visor_roles_etl.exporters.kmz import filter_indices


def export_excel_from_roles_bin(
    roles_bin: Path,
    output_path: Path,
    *,
    comunas: set[str] | None = None,
    destinos: set[str] | None = None,
    avaluo_min: int = 0,
    area_min_m2: float = 0.0,
) -> int:
    ds = read_roles_bin(roles_bin)
    idxs = filter_indices(
        ds, comunas=comunas, destinos=destinos, avaluo_min=avaluo_min, area_min_m2=area_min_m2
    )

    detail_rows = []
    agg: dict[tuple[str, str, str], list[float | int]] = defaultdict(lambda: [0, 0.0, 0])
    seen_rol_for_av: set[str] = set()

    for idx in idxs:
        info = ds.prop_info(idx)
        reg = region_for_sii_code(info["com_code"], info["comuna"])
        ha = info["area_m2"] / 10_000.0
        detail_rows.append(
            (
                info["rol_completo"],
                info["rol"],
                reg.roman,
                info["comuna"],
                info["destino"],
                round(ha, 4),
                round(info["area_m2"], 1),
                info["avaluo"],
                info["direccion"],
                info["bien_comun"],
                info["periodo"],
            )
        )
        key = (reg.roman, info["comuna"], info["destino"])
        agg[key][1] = float(agg[key][1]) + ha
        if info["rol_completo"] not in seen_rol_for_av:
            seen_rol_for_av.add(info["rol_completo"])
            agg[key][0] = int(agg[key][0]) + 1
            agg[key][2] = int(agg[key][2]) + info["avaluo"]

    summary_rows = [
        (reg_r, com, dest, vals[0], round(float(vals[1]), 2), vals[2])
        for (reg_r, com, dest), vals in sorted(agg.items())
    ]

    write_xlsx(
        output_path,
        [
            XlsxSheet(
                name="Predios Filtrados",
                headers=(
                    "ROL Completo", "ROL", "Región", "Comuna", "Destino SII",
                    "Superficie (ha)", "Superficie (m²)", "Avalúo Fiscal (CLP)",
                    "Dirección SII", "Bien Común", "Periodo",
                ),
                rows=detail_rows,
                col_styles=(0, 0, 0, 0, 0, 4, 2, 3, 0, 0, 0),
                col_widths=(16, 12, 8, 18, 22, 14, 14, 20, 34, 14, 10),
            ),
            XlsxSheet(
                name="Resumen",
                headers=("Región", "Comuna", "Destino SII", "Roles Únicos", "Superficie Total (ha)", "Avalúo Total (CLP)"),
                rows=summary_rows,
                col_styles=(0, 0, 0, 2, 4, 3),
                col_widths=(8, 18, 22, 14, 20, 22),
            ),
        ],
    )
    return len(idxs)

