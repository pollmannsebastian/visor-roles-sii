"""Exportador streaming unificado KML/KMZ desde `roles.bin` con soporte de filtros."""

from __future__ import annotations

import re
import tempfile
import zipfile
from collections import defaultdict
from pathlib import Path
from xml.sax.saxutils import escape

from visor_roles_etl.core.formats import RolesDataset, read_roles_bin
from visor_roles_etl.core.geo import mercator_a_lonlat

_CTRL_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f]")
_PALETTE = [
    ("ff2b39c0", "552b39c0"),
    ("ff0078e6", "550078e6"),
    ("ff00a838", "5500a838"),
    ("ffc85a17", "55c85a17"),
    ("ff8e24aa", "558e24aa"),
    ("ff00838f", "5500838f"),
]


def _xml(v: object) -> str:
    return escape(_CTRL_RE.sub("", str(v or "")).strip(), {'"': "&quot;", "'": "&apos;"})


def _fmt_clp(val: int) -> str:
    return f"${val:,.0f}".replace(",", ".") if val > 0 else "Sin dato"


def _fmt_area(m2: float) -> str:
    if m2 >= 10_000:
        return f"{m2 / 10_000:.2f} ha ({m2:,.0f} m²)".replace(",", ".")
    return f"{m2:,.0f} m²".replace(",", ".")


def filter_indices(
    ds: RolesDataset,
    *,
    comunas: set[str] | None = None,
    destinos: set[str] | None = None,
    avaluo_min: int = 0,
    area_min_m2: float = 0.0,
) -> list[int]:
    com_up = {c.strip().upper() for c in comunas} if comunas else None
    dest_up = {d.strip().upper() for d in destinos} if destinos else None
    out: list[int] = []
    for i, row in enumerate(ds.props):
        cname, ccode = ds.comunas[row[5]]
        if com_up and cname.upper() not in com_up and str(ccode) not in com_up:
            continue
        if dest_up:
            dc = chr(row[6]).upper() if row[6] else ""
            if dc not in dest_up:
                continue
        if row[15] < avaluo_min or row[4] < area_min_m2:
            continue
        out.append(i)
    return out


def export_kmz_from_roles_bin(
    roles_bin: Path,
    output_path: Path,
    *,
    mode: str = "poligonos",
    comunas: set[str] | None = None,
    destinos: set[str] | None = None,
    avaluo_min: int = 0,
    area_min_m2: float = 0.0,
) -> int:
    """Exporta `roles.bin` filtrado a `.kmz` o `.kml` en streaming (`compresslevel=6`)."""
    ds = read_roles_bin(roles_bin)
    idxs = filter_indices(
        ds, comunas=comunas, destinos=destinos, avaluo_min=avaluo_min, area_min_m2=area_min_m2
    )
    by_com: dict[int, list[int]] = defaultdict(list)
    for i in idxs:
        by_com[ds.props[i][5]].append(i)

    output_path.parent.mkdir(parents=True, exist_ok=True)
    is_kmz = output_path.suffix.lower() == ".kmz"

    def write_kml(target: Path) -> None:
        with open(target, "w", encoding="utf-8") as fk:
            fk.write('<?xml version="1.0" encoding="UTF-8"?>\n<kml xmlns="http://www.opengis.net/kml/2.2">\n<Document>\n')
            fk.write("<name>Roles Prediales SII (Exportación Filtrada)</name>\n")
            for ci in sorted(by_com.keys()):
                borde, relleno = _PALETTE[ci % len(_PALETTE)]
                fk.write(
                    f'<Style id="st_{ci}">'
                    f"<LineStyle><color>{borde}</color><width>1.2</width></LineStyle>"
                    f"<PolyStyle><color>{relleno}</color><fill>1</fill><outline>1</outline></PolyStyle>"
                    "</Style>\n"
                )
            for ci in sorted(by_com.keys()):
                cname, ccode = ds.comunas[ci]
                items = by_com[ci]
                fk.write(f"<Folder><name>{_xml(cname)} ({len(items)})</name>\n")
                for idx in items:
                    info = ds.prop_info(idx)
                    desc = (
                        f"<b>ROL:</b> {_xml(info['rol_completo'])}<br/>"
                        f"<b>Comuna:</b> {_xml(cname)} ({ccode})<br/>"
                        f"<b>Superficie:</b> {_xml(_fmt_area(info['area_m2']))}<br/>"
                        f"<b>Destino:</b> {_xml(info['destino'])}<br/>"
                        f"<b>Avalúo:</b> {_xml(_fmt_clp(info['avaluo']))}<br/>"
                        f"<b>Dirección:</b> {_xml(info['direccion'])}"
                    )
                    if mode == "puntos":
                        bb = info["bbox"]
                        lon, lat = mercator_a_lonlat(
                            0.5 * (bb[0] + bb[2]) + ds.origin_mx,
                            0.5 * (bb[1] + bb[3]) + ds.origin_my,
                        )
                        geom = f"<Point><coordinates>{lon:.6f},{lat:.6f},0</coordinates></Point>"
                    else:
                        parts = ds.prop_parts(idx)
                        frags = []
                        for rings in parts:
                            if not rings:
                                continue
                            def _ring(r):
                                cl = list(r) + ([r[0]] if r[0] != r[-1] else [])
                                return " ".join(
                                    f"{lon:.6f},{lat:.6f}"
                                    for lon, lat in (
                                        mercator_a_lonlat(px + ds.origin_mx, py + ds.origin_my)
                                        for px, py in cl
                                    )
                                )
                            xml = (
                                "<Polygon><tessellate>1</tessellate>"
                                f"<outerBoundaryIs><LinearRing><coordinates>{_ring(rings[0])}</coordinates></LinearRing></outerBoundaryIs>"
                            )
                            for h in rings[1:]:
                                xml += f"<innerBoundaryIs><LinearRing><coordinates>{_ring(h)}</coordinates></LinearRing></innerBoundaryIs>"
                            frags.append(xml + "</Polygon>")
                        geom = frags[0] if len(frags) == 1 else f"<MultiGeometry>{''.join(frags)}</MultiGeometry>"
                    fk.write(
                        f"<Placemark><name>{_xml(info['rol'])}</name><styleUrl>#st_{ci}</styleUrl>"
                        f"<description><![CDATA[{desc}]]></description>{geom}</Placemark>\n"
                    )
                fk.write("</Folder>\n")
            fk.write("</Document>\n</kml>\n")

    if is_kmz:
        with tempfile.TemporaryDirectory() as td:
            tmp_kml = Path(td) / "doc.kml"
            write_kml(tmp_kml)
            with zipfile.ZipFile(output_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as kmz:
                kmz.write(tmp_kml, arcname="doc.kml")
    else:
        write_kml(output_path)
    return len(idxs)

