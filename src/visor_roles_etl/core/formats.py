"""Lectores/escritores tipados y validados (sin `assert`) para los formatos binarios y de usuario."""

from __future__ import annotations

import struct
from dataclasses import dataclass
from pathlib import Path

ROLES_HDR_1 = struct.Struct("<8sIIIIIII")
ROLES_HDR_2 = struct.Struct("<dd12x")
ROLES_COMUNA = struct.Struct("<III")
ROLES_PROP = struct.Struct("<fffffHHIIIIIIIIQHHI")
ROLES_PAIR = struct.Struct("<II")

DESTINOS_SII: dict[str, str] = {
    "A": "Agrícola",
    "B": "Agroindustrial",
    "C": "Comercio",
    "D": "Deporte y Recreación",
    "E": "Educación y Cultura",
    "F": "Forestal",
    "G": "Hotel, Motel",
    "H": "Habitacional",
    "I": "Industria",
    "K": "Bien Común",
    "L": "Bodega y Almacenaje",
    "M": "Minería",
    "O": "Oficina",
    "P": "Administración Pública y Defensa",
    "Q": "Culto",
    "S": "Salud",
    "T": "Transporte y Telecomunicaciones",
    "V": "Otros no considerados",
    "W": "Sitio Eriazo",
    "Y": "Gallineros, chancheras y otros",
    "Z": "Estacionamiento",
}


@dataclass(slots=True)
class RolesDataset:
    origin_mx: float
    origin_my: float
    comunas: list[tuple[str, int]]
    props: list[tuple]
    buf: bytes
    off_polys: int
    off_rings: int
    off_verts: int
    strings: bytes

    def prop_rol(self, idx: int) -> tuple[int, int, int]:
        row = self.props[idx]
        com_code = self.comunas[row[5]][1]
        return com_code, row[7], row[8]

    def prop_rol_str(self, idx: int) -> str:
        c, m, p = self.prop_rol(idx)
        return f"{c}-{m}-{p}"

    def prop_info(self, idx: int) -> dict:
        row = self.props[idx]
        c_idx, dest, manz, pred = row[5], row[6], row[7], row[8]
        d_off, d_len, bc_off, bc_len = row[11], row[12], row[13], row[14]
        avaluo, sem, agno = row[15], row[16], row[17]
        com_name, com_code = self.comunas[c_idx]
        dest_ch = chr(dest).upper() if dest else ""
        return {
            "idx": idx,
            "bbox": (row[0], row[1], row[2], row[3]),
            "area_m2": row[4],
            "comuna": com_name,
            "com_code": com_code,
            "destino_code": dest_ch,
            "destino": DESTINOS_SII.get(dest_ch, "Sin dato") if dest_ch else "Sin dato",
            "manzana": manz,
            "predio": pred,
            "rol": f"{manz}-{pred}",
            "rol_completo": f"{com_code}-{manz}-{pred}",
            "direccion": self.strings[d_off : d_off + d_len].decode("utf-8", "replace") if d_len else "Sin dato",
            "bien_comun": self.strings[bc_off : bc_off + bc_len].decode("utf-8", "replace") if bc_len else "No",
            "avaluo": avaluo,
            "periodo": f"{sem}-{agno}" if sem and agno else "",
        }

    def prop_parts(self, idx: int) -> list[list[list[tuple[float, float]]]]:
        row = self.props[idx]
        p_start, p_count = row[9], row[10]
        parts: list[list[list[tuple[float, float]]]] = []
        for pi in range(p_start, p_start + p_count):
            r_start, r_count = ROLES_PAIR.unpack_from(self.buf, self.off_polys + pi * 8)
            rings: list[list[tuple[float, float]]] = []
            for ri in range(r_start, r_start + r_count):
                v_start, v_count = ROLES_PAIR.unpack_from(self.buf, self.off_rings + ri * 8)
                vals = struct.unpack_from(f"<{v_count * 2}f", self.buf, self.off_verts + v_start * 8)
                rings.append([(vals[k], vals[k + 1]) for k in range(0, len(vals), 2)])
            parts.append(rings)
        return parts


def read_roles_bin(path: Path) -> RolesDataset:
    """Carga y valida `ROLESBN1` (`roles.bin`) lanzando `ValueError` si está corrupto."""
    buf = path.read_bytes()
    if len(buf) < 64:
        raise ValueError(f"roles.bin demasiado pequeño: {path}")
    magic, ver, n_com, n_props, n_polys, n_rings, n_verts, s_len = ROLES_HDR_1.unpack_from(buf, 0)
    if magic != b"ROLESBN1" or ver != 1:
        raise ValueError(f"Cabecera inválida en roles.bin: magic={magic!r}, version={ver}")
    origin_mx, origin_my = struct.unpack_from("<dd", buf, 36)

    off_com = 64
    off_props = off_com + n_com * 12
    off_polys = off_props + n_props * 72
    off_rings = off_polys + n_polys * 8
    off_verts = off_rings + n_rings * 8
    off_strs = off_verts + n_verts * 8
    expected = off_strs + s_len
    if len(buf) != expected:
        raise ValueError(f"Tamaño inesperado en roles.bin: {len(buf)} bytes (esperado {expected})")

    strings = buf[off_strs : off_strs + s_len]
    comunas: list[tuple[str, int]] = []
    for i in range(n_com):
        so, sl, code = ROLES_COMUNA.unpack_from(buf, off_com + i * 12)
        comunas.append((strings[so : so + sl].decode("utf-8", "replace"), code))

    props = [ROLES_PROP.unpack_from(buf, off_props + i * 72) for i in range(n_props)]
    return RolesDataset(
        origin_mx=origin_mx,
        origin_my=origin_my,
        comunas=comunas,
        props=props,
        buf=buf,
        off_polys=off_polys,
        off_rings=off_rings,
        off_verts=off_verts,
        strings=strings,
    )


def rol_sort_key(rol: str) -> tuple[tuple[int, int | str], ...]:
    """Ordenamiento numérico de ROL (`7301-200-1` antes que `7301-1000-1`)."""
    out: list[tuple[int, int | str]] = []
    for part in rol.split("-"):
        p = part.strip()
        if p.isdigit():
            out.append((0, int(p)))
        else:
            out.append((1, p))
    return tuple(out)

