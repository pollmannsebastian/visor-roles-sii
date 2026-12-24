"""
Cruza los polígonos dibujados a mano en Propiedades.kml con los polígonos oficiales
del SII contenidos en roles.bin (Colbún, Linares, Longaví).

Estrategia de cruce (en metros Web Mercator, acelerada por grilla espacial):
  1. Solapamiento real (maneja polígonos agrupados con VARIOS roles SII y predios grandes):
       - Si >= 35% del polígono SII cae dentro del polígono manual, se vincula.
       - Si >= 35% del polígono manual cae dentro del polígono SII, se vincula.
       - Si el centro de gravedad (centroide de área) del polígono manual cae dentro del SII, se vincula.
  2. Respaldo por proximidad: si no hubo cruce directo, busca el polígono SII más cercano
     a <= 60 m del centroide (corrige dibujos levemente desplazados).
  3. Sin coincidencia: los polígonos fuera de cobertura (otras comunas) o > 60 m se conservan
     tal cual en la carpeta "Sin coincidencia SII" para no perder ningún dato.

Genera:
  - propiedades_sii_enriquecido.kmz  (liviano, rápido en Google Earth, con tu estructura de carpetas)
  - reporte_cruce_propiedades.csv    (tabla de auditoría para Excel con todos los cruces y métricas)

No requiere librerías externas (solo biblioteca estándar de Python).
"""

from __future__ import annotations

import csv
import html
import math
import re
import struct
import tempfile
import zipfile
from collections import defaultdict
from pathlib import Path
from xml.etree import ElementTree as ET
from xml.sax.saxutils import escape

CARPETA_BASE = Path(__file__).resolve().parent.parent
ARCHIVO_KML_USUARIO = CARPETA_BASE / "data" / "personal" / "Propiedades.kml"
ARCHIVO_ROLES_BIN = CARPETA_BASE / "visor_roles" / "data" / "roles.bin"
ARCHIVO_KMZ_SALIDA = CARPETA_BASE / "data" / "exports" / "propiedades_sii_enriquecido.kmz"
ARCHIVO_CSV_SALIDA = CARPETA_BASE / "data" / "exports" / "reporte_cruce_propiedades.csv"
ARCHIVO_NOTAS_BIN = CARPETA_BASE / "visor_roles" / "data" / "notas.bin"

MERCATOR_R = 6378137.0
CELL_SIZE = 250.0  # metros por celda de grilla espacial
MIN_OVERLAP_FRAC = 0.35
MAX_NEAREST_DIST_M = 60.0

_CTRL_CHARS_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f]")
_TAG_RE = re.compile(r"<[^>]+>")
_URL_RE = re.compile(r"https?://[^\s\"'<>]+")
_GENERIC_ROLE_NAME_RE = re.compile(
    r"^(compra|comprar|campo|camoo|ampo|terreno|tereno|terrreno|loteo|lote|sitio|parcela|predio|"
    r"casa|local|galpon|galpón|rol|revisar rol|propiedad|vivero|capilla|tranque|"
    r"peladero|untitled polygon|polígono sin título|poligono sin titulo|sin nombre|"
    r"sin título|sin titulo|nuevo polígono|estacionamiento|bodega|oficina|dpto|copia|test|otro|\s)+$",
    re.IGNORECASE,
)


def html_a_lineas(raw_html: str) -> list[str]:
    if not raw_html:
        return []
    txt = re.sub(r"<br\s*/?>", "\n", raw_html, flags=re.IGNORECASE)
    txt = re.sub(r"</div>", "\n", txt, flags=re.IGNORECASE)
    txt = _TAG_RE.sub(" ", txt)
    txt = html.unescape(txt).replace("\xa0", " ").replace("\r", "\n")
    return [re.sub(r"\s+", " ", ln).strip() for ln in txt.split("\n") if ln.strip()]


def es_precio_o_url(texto: str) -> bool:
    sl = texto.lower().strip()
    if sl.startswith("http") or "www." in sl or ".cl/" in sl or ".com/" in sl:
        return True
    if re.match(r"^(uf|clp|\$|usd)?\s*[\d.,]+\s*(mm|m|millones|ha|há|hectareas|hectáreas|m2|m²)?\b", sl):
        if len(re.sub(r"[\d.,\s]+", "", sl)) <= 12:
            return True
    return False


def resolver_nombre_y_filtro_rol(folder: str, nombre: str, desc_html: str) -> tuple[str | None, bool]:
    """
    Si el polígono está en la carpeta 'Roles':
      - Si tiene nombre genérico ('campo', 'compra campo', 'terreno', 'untitled polygon', etc.),
        intenta rescatar el nombre real desde la primera línea válida de la descripción.
      - Si tampoco tiene un nombre real en la descripción, retorna (None, False) para omitirlo
        de 'Roles (marcados)' (queda como polígono SII normal).
    """
    if folder != "Roles":
        return nombre, False
    if not _GENERIC_ROLE_NAME_RE.match(nombre.strip()):
        return nombre, False
    for linea in html_a_lineas(desc_html):
        if len(linea) >= 3 and not es_precio_o_url(linea) and not _GENERIC_ROLE_NAME_RE.match(linea):
            return linea, True
    return None, False

# Colores de respaldo genéricos (formato KML AABBGGRR)
COLORES_CARPETA = {
    "Favoritos": ("ffd27619", "40ffffff"),
    "En estudio": ("ff9aa626", "40ffffff"),
    "Roles": ("ff2f2fd3", "405053ef"),
    "En venta/Terrenos": ("ff2f2fd3", "4026a7ff"),
    "En venta/Locales": ("ff2f2fd3", "4026a7ff"),
    "En venta/Campos": ("ff2f2fd3", "4026a7ff"),
    "En venta/Casas": ("ff2f2fd3", "4026a7ff"),
    "En venta/locales": ("ff2f2fd3", "4026a7ff"),
    "En venta/campos": ("ff2f2fd3", "4026a7ff"),
    "Conocidos": ("ffc06b5c", "405053ef"),
    "Sin coincidencia SII": ("ff808080", "44808080"),
}


def strip_tag(tag: str) -> str:
    return tag.split("}", 1)[1] if "}" in tag else tag


def limpiar_xml(valor: object) -> str:
    if valor is None:
        return ""
    texto = _CTRL_CHARS_RE.sub("", str(valor)).strip()
    return escape(texto, {'"': "&quot;", "'": "&apos;"})


def html_a_texto(raw_html: str) -> str:
    if not raw_html:
        return ""
    txt = re.sub(r"<br\s*/?>", " | ", raw_html, flags=re.IGNORECASE)
    txt = re.sub(r"</div>", " | ", txt, flags=re.IGNORECASE)
    txt = _TAG_RE.sub(" ", txt)
    txt = html.unescape(txt)
    txt = txt.replace("\xa0", " ").replace("\r", " ").replace("\n", " ")
    txt = re.sub(r"\s*\|\s*(\|\s*)+", " | ", txt)
    txt = re.sub(r"\s+", " ", txt).strip(" |")
    return txt


def extraer_links(raw_html: str) -> list[str]:
    if not raw_html:
        return []
    encontrados = _URL_RE.findall(html.unescape(raw_html))
    unicos: list[str] = []
    for u in encontrados:
        u_clean = u.rstrip(").,;")
        if u_clean not in unicos:
            unicos.append(u_clean)
    return unicos


def lonlat_a_mercator(lon_deg: float, lat_deg: float) -> tuple[float, float]:
    lat_c = max(min(lat_deg, 85.05112878), -85.05112878)
    mx = MERCATOR_R * math.radians(lon_deg)
    my = MERCATOR_R * math.log(math.tan(math.pi * 0.25 + math.radians(lat_c) * 0.5))
    return mx, my


def mercator_a_lonlat(mx: float, my: float) -> tuple[float, float]:
    lon = math.degrees(mx / MERCATOR_R)
    lat = math.degrees(2.0 * math.atan(math.exp(my / MERCATOR_R)) - math.pi * 0.5)
    return lon, lat


DESTINOS_SII = {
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
    "Z": "Estacionamiento",
}


def formatear_clp(valor: int) -> str:
    if valor <= 0:
        return "Sin dato"
    return f"${valor:,.0f}".replace(",", ".")


def formatear_area(area_m2: float) -> str:
    if area_m2 >= 10000:
        ha = area_m2 / 10000.0
        return f"{ha:,.2f} ha ({area_m2:,.0f} m²)".replace(",", "X").replace(".", ",").replace("X", ".")
    return f"{area_m2:,.0f} m²".replace(",", ".")


def centroide_y_area(ring: list[tuple[float, float]]) -> tuple[float, float, float]:
    """Calcula el centro de gravedad (centroide de área) y área planar de un anillo."""
    n = len(ring)
    if n < 3:
        return (ring[0][0], ring[0][1], 0.0) if ring else (0.0, 0.0, 0.0)
    a2 = 0.0
    cx = 0.0
    cy = 0.0
    for i in range(n):
        x0, y0 = ring[i]
        x1, y1 = ring[(i + 1) % n]
        cross = x0 * y1 - x1 * y0
        a2 += cross
        cx += (x0 + x1) * cross
        cy += (y0 + y1) * cross
    if abs(a2) < 1e-6:
        return sum(p[0] for p in ring) / n, sum(p[1] for p in ring) / n, 0.0
    return cx / (3.0 * a2), cy / (3.0 * a2), abs(a2) * 0.5


def point_in_ring(ring: list[tuple[float, float]], px: float, py: float) -> bool:
    n = len(ring)
    if n < 3:
        return False
    inside = False
    j = n - 1
    for i in range(n):
        xi, yi = ring[i]
        xj, yj = ring[j]
        if ((yi > py) != (yj > py)) and (px < (xj - xi) * (py - yi) / (yj - yi) + xi):
            inside = not inside
        j = i
    return inside


def point_in_rings(rings: list[list[tuple[float, float]]], px: float, py: float) -> bool:
    """True si el punto cae dentro del anillo exterior y fuera de cualquier hueco."""
    if not rings or not point_in_ring(rings[0], px, py):
        return False
    for hole in rings[1:]:
        if point_in_ring(hole, px, py):
            return False
    return True


def dist_point_to_segment(px: float, py: float, x1: float, y1: float, x2: float, y2: float) -> float:
    dx = x2 - x1
    dy = y2 - y1
    l2 = dx * dx + dy * dy
    if l2 == 0.0:
        return math.hypot(px - x1, py - y1)
    t = max(0.0, min(1.0, ((px - x1) * dx + (py - y1) * dy) / l2))
    return math.hypot(px - (x1 + t * dx), py - (y1 + t * dy))


def dist_point_to_ring(px: float, py: float, ring: list[tuple[float, float]]) -> float:
    n = len(ring)
    best = float("inf")
    for i in range(n):
        x1, y1 = ring[i]
        x2, y2 = ring[(i + 1) % n]
        d = dist_point_to_segment(px, py, x1, y1, x2, y2)
        if d < best:
            best = d
    return best


def sample_fraction(
    inner_bbox: tuple[float, float, float, float],
    in_inner_fn,
    in_other_fn,
    grid_n: int = 12,
) -> float:
    """Estima qué fracción del polígono `inner` cae dentro de `other` mediante grilla regular."""
    x0, y0, x1, y1 = inner_bbox
    w = x1 - x0
    h = y1 - y0
    if w <= 0.0 or h <= 0.0:
        return 0.0
    hits_inner = 0
    hits_both = 0
    step_x = w / grid_n
    step_y = h / grid_n
    for iy in range(grid_n):
        py = y0 + (iy + 0.5) * step_y
        for ix in range(grid_n):
            px = x0 + (ix + 0.5) * step_x
            if in_inner_fn(px, py):
                hits_inner += 1
                if in_other_fn(px, py):
                    hits_both += 1
    if hits_inner == 0:
        return 0.0
    return hits_both / hits_inner


class SiiIndex:
    """Carga roles.bin y construye una grilla espacial rápida en metros relativos."""

    def __init__(self, path: Path) -> None:
        buf = path.read_bytes()
        magic, ver, n_com, n_props, n_polys, n_rings, n_verts, s_len = struct.unpack_from(
            "<8sIIIIIII", buf, 0
        )
        if magic != b"ROLESBN1" or ver != 1:
            raise ValueError(f"Cabecera inválida en roles.bin: magic={magic!r}, ver={ver}")
        self.origin_mx, self.origin_my = struct.unpack_from("<dd", buf, 36)

        off_com = 64
        off_props = off_com + n_com * 12
        off_polys = off_props + n_props * 72
        off_rings = off_polys + n_polys * 8
        off_verts = off_rings + n_rings * 8
        off_strs = off_verts + n_verts * 8
        self.strings = buf[off_strs : off_strs + s_len]

        self.comunas: list[tuple[str, int]] = []
        for i in range(n_com):
            so, sl, code = struct.unpack_from("<III", buf, off_com + i * 12)
            self.comunas.append((self.strings[so : so + sl].decode("utf-8"), code))

        self.props = []
        self.grid: dict[tuple[int, int], list[int]] = defaultdict(list)
        for i in range(n_props):
            row = struct.unpack_from("<fffffHHIIIIIIIIQHHI", buf, off_props + i * 72)
            self.props.append(row)
            min_x, min_y, max_x, max_y = row[0], row[1], row[2], row[3]
            gx0 = int(math.floor(min_x / CELL_SIZE))
            gx1 = int(math.floor(max_x / CELL_SIZE))
            gy0 = int(math.floor(min_y / CELL_SIZE))
            gy1 = int(math.floor(max_y / CELL_SIZE))
            # Evitar insertar polígonos gigantes en miles de celdas innecesarias si existieran
            if (gx1 - gx0 + 1) * (gy1 - gy0 + 1) <= 4000:
                for gx in range(gx0, gx1 + 1):
                    for gy in range(gy0, gy1 + 1):
                        self.grid[(gx, gy)].append(i)
            else:
                for gx in range(gx0, gx1 + 1, 2):
                    for gy in range(gy0, gy1 + 1, 2):
                        self.grid[(gx, gy)].append(i)

        self._polys_buf = buf
        self._off_polys = off_polys
        self._off_rings = off_rings
        self._off_verts = off_verts

    def prop_info(self, idx: int) -> dict:
        row = self.props[idx]
        min_x, min_y, max_x, max_y, area_m2 = row[0], row[1], row[2], row[3], row[4]
        c_idx, dest, manz, pred = row[5], row[6], row[7], row[8]
        d_off, d_len, bc_off, bc_len = row[11], row[12], row[13], row[14]
        avaluo, sem, agno = row[15], row[16], row[17]
        com_name, com_code = self.comunas[c_idx]
        direccion = self.strings[d_off : d_off + d_len].decode("utf-8") if d_len else "Sin dato"
        bien_comun = self.strings[bc_off : bc_off + bc_len].decode("utf-8") if bc_len else "No"
        return {
            "idx": idx,
            "bbox": (min_x, min_y, max_x, max_y),
            "area_m2": area_m2,
            "comuna": com_name,
            "com_code": com_code,
            "destino": DESTINOS_SII.get(chr(dest).upper(), "Sin dato") if dest else "Sin dato",
            "manzana": manz,
            "predio": pred,
            "rol": f"{manz}-{pred}",
            "rol_completo": f"{com_code}-{manz}-{pred}",
            "direccion": direccion,
            "bien_comun": bien_comun,
            "avaluo": avaluo,
            "periodo": f"{sem}-{agno}" if sem and agno else "",
        }

    def prop_parts(self, idx: int) -> list[list[list[tuple[float, float]]]]:
        row = self.props[idx]
        p_start, p_count = row[9], row[10]
        parts = []
        for pi in range(p_start, p_start + p_count):
            r_start, r_count = struct.unpack_from("<II", self._polys_buf, self._off_polys + pi * 8)
            rings = []
            for ri in range(r_start, r_start + r_count):
                v_start, v_count = struct.unpack_from("<II", self._polys_buf, self._off_rings + ri * 8)
                vals = struct.unpack_from(
                    f"<{v_count * 2}f", self._polys_buf, self._off_verts + v_start * 8
                )
                rings.append([(vals[k], vals[k + 1]) for k in range(0, len(vals), 2)])
            parts.append(rings)
        return parts

    def contains(self, idx: int, px: float, py: float) -> bool:
        row = self.props[idx]
        if not (row[0] <= px <= row[2] and row[1] <= py <= row[3]):
            return False
        for rings in self.prop_parts(idx):
            if point_in_rings(rings, px, py):
                return True
        return False

    def candidates_bbox(self, x0: float, y0: float, x1: float, y1: float) -> set[int]:
        gx0 = int(math.floor(x0 / CELL_SIZE))
        gx1 = int(math.floor(x1 / CELL_SIZE))
        gy0 = int(math.floor(y0 / CELL_SIZE))
        gy1 = int(math.floor(y1 / CELL_SIZE))
        cands: set[int] = set()
        for gx in range(gx0, gx1 + 1):
            for gy in range(gy0, gy1 + 1):
                lst = self.grid.get((gx, gy))
                if lst:
                    cands.update(lst)
        return cands


def extraer_estilos_kml(root) -> tuple[dict[str, tuple[str, str]], dict[str, str]]:
    """Extrae estilos (<Style> y <gx:CascadingStyle>) y <StyleMap> de Google Earth."""
    styles: dict[str, tuple[str, str]] = {}
    stylemaps: dict[str, str] = {}

    def get_id(el) -> str:
        for k, v in el.attrib.items():
            if strip_tag(k) == "id":
                return v
        return ""

    def parse_style_el(st_el) -> tuple[str, str]:
        lc, pc = "", ""
        for ch in st_el:
            ct = strip_tag(ch.tag)
            if ct == "LineStyle":
                for x in ch:
                    if strip_tag(x.tag) == "color" and x.text:
                        lc = x.text.strip().lower()
            elif ct == "PolyStyle":
                for x in ch:
                    if strip_tag(x.tag) == "color" and x.text:
                        pc = x.text.strip().lower()
        return lc, pc

    for el in root.iter():
        t = strip_tag(el.tag)
        if t == "Style":
            sid = get_id(el)
            if sid:
                styles[sid] = parse_style_el(el)
        elif t == "CascadingStyle":
            sid = get_id(el)
            if sid:
                st = next((c for c in el if strip_tag(c.tag) == "Style"), None)
                if st is not None:
                    styles[sid] = parse_style_el(st)
        elif t == "StyleMap":
            smid = get_id(el)
            if smid:
                for pair in el:
                    if strip_tag(pair.tag) == "Pair":
                        key = next((x.text.strip() for x in pair if strip_tag(x.tag) == "key" and x.text), "")
                        url = next((x.text.strip().lstrip("#") for x in pair if strip_tag(x.tag) == "styleUrl" and x.text), "")
                        if key == "normal" and url:
                            stylemaps[smid] = url
    return styles, stylemaps


def parsear_propiedades_kml(kml_path: Path, origin_mx: float, origin_my: float) -> tuple[list[dict], int, int]:
    tree = ET.parse(kml_path)
    root = tree.getroot()
    styles, stylemaps = extraer_estilos_kml(root)
    items: list[dict] = []
    promoted_count = 0
    dropped_generic_count = 0

    def resolve_colors(surl: str, folder: str) -> tuple[str, str]:
        sid = surl.lstrip("#")
        if sid in stylemaps:
            sid = stylemaps[sid]
        lc, pc = styles.get(sid, ("", ""))
        fb_l, fb_p = COLORES_CARPETA.get(folder, ("ff2f2fd3", "405053ef"))
        return (lc if len(lc) == 8 else fb_l, pc if len(pc) == 8 else fb_p)

    def walk(elem, path: str) -> None:
        nonlocal promoted_count, dropped_generic_count
        t = strip_tag(elem.tag)
        if t in ("Document", "Folder"):
            nm = next((c.text.strip() for c in elem if strip_tag(c.tag) == "name" and c.text), "")
            if path == "" and nm == "Propiedades":
                cur = ""
            elif nm:
                cur = f"{path}/{nm}" if path else nm
            else:
                cur = path
            for c in elem:
                ct = strip_tag(c.tag)
                if ct in ("Folder", "Document"):
                    walk(c, cur)
                elif ct == "Placemark":
                    pnm = next((x.text.strip() for x in c if strip_tag(x.tag) == "name" and x.text), "Sin nombre")
                    pdesc = next((x.text.strip() for x in c if strip_tag(x.tag) == "description" and x.text), "")
                    surl = next((x.text.strip() for x in c if strip_tag(x.tag) == "styleUrl" and x.text), "")
                    folder_name = cur or "Sin carpeta"

                    # Filtrar nombres genéricos en 'Roles' y promover nombres reales desde la descripción
                    nombre_final, fue_promovido = resolver_nombre_y_filtro_rol(folder_name, pnm, pdesc)
                    if nombre_final is None:
                        dropped_generic_count += 1
                        continue
                    if fue_promovido:
                        promoted_count += 1
                    pnm = nombre_final

                    line_color, poly_color = resolve_colors(surl, folder_name)
                    # Extraer TODOS los polígonos (incluye MultiGeometry con varios <Polygon>)
                    poly_els = [x for x in c.iter() if strip_tag(x.tag) == "Polygon"]
                    if not poly_els:
                        continue
                    rings_ll: list[list[tuple[float, float]]] = []
                    rings_m: list[list[tuple[float, float]]] = []
                    for poly_el in poly_els:
                        outer = next((x for x in poly_el if strip_tag(x.tag) == "outerBoundaryIs"), None)
                        if outer is None:
                            continue
                        for boundary in [outer] + [x for x in poly_el if strip_tag(x.tag) == "innerBoundaryIs"]:
                            coord_el = next((x for x in boundary.iter() if strip_tag(x.tag) == "coordinates"), None)
                            if coord_el is None or not coord_el.text:
                                continue
                            r_ll = []
                            r_m = []
                            for tok in coord_el.text.strip().split():
                                parts = tok.split(",")
                                lon, lat = float(parts[0]), float(parts[1])
                                mx, my = lonlat_a_mercator(lon, lat)
                                r_ll.append((lon, lat))
                                r_m.append((mx - origin_mx, my - origin_my))
                            if len(r_m) > 1 and r_m[0] == r_m[-1]:
                                r_m = r_m[:-1]
                            if len(r_m) >= 3:
                                rings_ll.append(r_ll)
                                rings_m.append(r_m)
                    if not rings_m:
                        continue
                    cx, cy, area_m2 = centroide_y_area(rings_m[0])
                    xs = [p[0] for p in rings_m[0]]
                    ys = [p[1] for p in rings_m[0]]
                    items.append(
                        {
                            "uid": len(items),
                            "folder": folder_name,
                            "name": pnm,
                            "desc_html": pdesc,
                            "desc_text": html_a_texto(pdesc),
                            "links": extraer_links(pdesc),
                            "line_color": line_color,
                            "poly_color": poly_color,
                            "rings_ll": rings_ll,
                            "rings_m": rings_m,
                            "bbox": (min(xs), min(ys), max(xs), max(ys)),
                            "centroid": (cx, cy),
                            "area_m2": area_m2,
                        }
                    )

    for ch in root:
        walk(ch, "")
    return items, promoted_count, dropped_generic_count


def polygon_kml_from_sii_parts(
    parts: list[list[list[tuple[float, float]]]], origin_mx: float, origin_my: float
) -> str:
    frags = []
    for rings in parts:
        if not rings:
            continue
        def ring_str(r):
            closed = list(r)
            if closed[0] != closed[-1]:
                closed.append(closed[0])
            coords = []
            for rx, ry in closed:
                lon, lat = mercator_a_lonlat(rx + origin_mx, ry + origin_my)
                coords.append(f"{lon:.6f},{lat:.6f}")
            return " ".join(coords)

        xml = (
            "<Polygon><tessellate>1</tessellate>"
            f"<outerBoundaryIs><LinearRing><coordinates>{ring_str(rings[0])}</coordinates></LinearRing></outerBoundaryIs>"
        )
        for hole in rings[1:]:
            xml += f"<innerBoundaryIs><LinearRing><coordinates>{ring_str(hole)}</coordinates></LinearRing></innerBoundaryIs>"
        xml += "</Polygon>"
        frags.append(xml)
    if len(frags) == 1:
        return frags[0]
    return f"<MultiGeometry>{''.join(frags)}</MultiGeometry>"


def polygon_kml_from_ll(rings_ll: list[list[tuple[float, float]]]) -> str:
    def ring_str(r):
        closed = list(r)
        if closed[0] != closed[-1]:
            closed.append(closed[0])
        return " ".join(f"{lon:.6f},{lat:.6f}" for lon, lat in closed)

    xml = (
        "<Polygon><tessellate>1</tessellate>"
        f"<outerBoundaryIs><LinearRing><coordinates>{ring_str(rings_ll[0])}</coordinates></LinearRing></outerBoundaryIs>"
    )
    for hole in rings_ll[1:]:
        xml += f"<innerBoundaryIs><LinearRing><coordinates>{ring_str(hole)}</coordinates></LinearRing></innerBoundaryIs>"
    xml += "</Polygon>"
    return xml


def kml_color_a_rgba_u32(kml_hex: str) -> int:
    """Convierte color KML AABBGGRR a RGBA empaquetado u32 little-endian (r<<24|g<<16|b<<8|a)."""
    h = kml_hex.strip().lstrip("#")
    if len(h) != 8:
        return (0 << 24) | (170 << 16) | (255 << 8) | 255
    a = int(h[0:2], 16)
    b = int(h[2:4], 16)
    g = int(h[4:6], 16)
    r = int(h[6:8], 16)
    return (r << 24) | (g << 16) | (b << 8) | a


def exportar_notas_bin(
    sii_annotations: dict[int, list[tuple[dict, str, float]]],
    user_roles_map: dict[int, list[str]],
    salida: Path,
) -> None:
    """Genera visor_roles/data/notas.bin (NOTASBN2 v2) con colores exactos de borde y relleno."""
    from collections import Counter

    str_buf = bytearray()
    str_map: dict[str, tuple[int, int]] = {}

    def add_str(txt: str) -> tuple[int, int]:
        if not txt:
            return 0, 0
        hit = str_map.get(txt)
        if hit is not None:
            return hit
        enc = txt.encode("utf-8")
        off = len(str_buf)
        ln = len(enc)
        str_buf.extend(enc)
        val = (off, ln)
        str_map[txt] = val
        return val

    # Carpetas únicas ordenadas (siempre asegurando que existan las principales)
    folder_color_votes: dict[str, Counter] = defaultdict(Counter)
    for anns in sii_annotations.values():
        for it, _, _ in anns:
            folder_color_votes[it["folder"]][(it["line_color"], it["poly_color"])] += 1

    folder_names = sorted(folder_color_votes.keys())
    folder_idx_map = {fn: i for i, fn in enumerate(folder_names)}

    folders_packed = []
    for fn in folder_names:
        no, nl = add_str(fn)
        fb_l, fb_p = COLORES_CARPETA.get(fn, ("ff2f2fd3", "405053ef"))
        (line_kml, poly_kml) = folder_color_votes[fn].most_common(1)[0][0] if folder_color_votes[fn] else (fb_l, fb_p)
        line_rgba = kml_color_a_rgba_u32(line_kml)
        fill_rgba = kml_color_a_rgba_u32(poly_kml)
        folders_packed.append((no, nl, line_rgba, fill_rgba))

    entries_packed = []
    for s_idx in sorted(sii_annotations.keys()):
        for it, met, _ in sii_annotations[s_idx]:
            f_idx = folder_idx_map[it["folder"]]
            agrupados = user_roles_map[it["uid"]]
            group_count = min(len(agrupados), 65535)
            group_str = ", ".join(agrupados) if len(agrupados) > 1 else ""
            name_o, name_l = add_str(it["name"])
            met_o, met_l = add_str(met)
            desc_o, desc_l = add_str(it["desc_text"])
            links_o, links_l = add_str("\n".join(it["links"]))
            grp_o, grp_l = add_str(group_str)
            entries_packed.append((
                s_idx, f_idx, group_count,
                name_o, name_l,
                met_o, met_l,
                desc_o, desc_l,
                links_o, links_l,
                grp_o, grp_l,
            ))

    salida.parent.mkdir(parents=True, exist_ok=True)
    with open(salida, "wb") as f:
        # Header: 24 bytes (magic NOTASBN2, version 2)
        f.write(struct.pack(
            "<8sIIII",
            b"NOTASBN2",
            2,
            len(folders_packed),
            len(entries_packed),
            len(str_buf),
        ))
        assert f.tell() == 24
        # Carpetas: 16 bytes c/u (name_off, name_len, line_rgba, fill_rgba)
        for no, nl, line_rgba, fill_rgba in folders_packed:
            f.write(struct.pack("<IIII", no, nl, line_rgba, fill_rgba))
        # Entradas: 48 bytes c/u
        for row in entries_packed:
            f.write(struct.pack("<IHHIIIIIIIIII", *row))
        f.write(str_buf)

    print(
        f"Notas binarias (Rust v2): {salida} "
        f"({salida.stat().st_size / 1024:.1f} KB, {len(folders_packed)} carpetas, {len(entries_packed)} vínculos)"
    )


def main() -> None:
    print("Cargando índice espacial SII desde roles.bin...")
    sii = SiiIndex(ARCHIVO_ROLES_BIN)
    print(f"  -> {len(sii.props):,} polígonos SII indexados".replace(",", "."))

    if not ARCHIVO_KML_USUARIO.exists():
        alt = CARPETA_BASE / "Propiedades.kml"
        if alt.exists():
            kml_activo = alt
        else:
            print(f"No se encontró {ARCHIVO_KML_USUARIO} ni {alt}. Omitiendo cruce.")
            return
    else:
        kml_activo = ARCHIVO_KML_USUARIO
    print(f"Leyendo {kml_activo.name}...")
    user_items, promoted_count, dropped_generic_count = parsear_propiedades_kml(
        kml_activo, sii.origin_mx, sii.origin_my
    )
    print(f"  -> {len(user_items)} polígonos manuales con nombre válido")
    print(f"  -> {promoted_count} nombres rescatados desde descripción (antes 'campo', 'compra', etc.)")
    print(f"  -> {dropped_generic_count} roles genéricos omitidos de 'Roles (marcados)'")

    # Resultado por polígono SII (permite acumular varios comentarios/dueños si se traslapan)
    sii_annotations: dict[int, list[tuple[dict, str, float]]] = defaultdict(list)
    unmatched: list[dict] = []
    csv_rows: list[list[str]] = []

    stats = defaultdict(int)
    multi_rol_count = 0

    for item in user_items:
        ux0, uy0, ux1, uy1 = item["bbox"]
        ucx, ucy = item["centroid"]
        u_rings = item["rings_m"]

        def in_user(px: float, py: float) -> bool:
            return ux0 <= px <= ux1 and uy0 <= py <= uy1 and point_in_rings(u_rings, px, py)

        cands = sii.candidates_bbox(ux0, uy0, ux1, uy1)
        matched_ids: list[tuple[int, str, float]] = []  # (sii_idx, metodo, dist_o_frac)

        for s_idx in cands:
            s_row = sii.props[s_idx]
            sx0, sy0, sx1, sy1 = s_row[0], s_row[1], s_row[2], s_row[3]
            if sx1 < ux0 or sx0 > ux1 or sy1 < uy0 or sy0 > uy1:
                continue

            parts = sii.prop_parts(s_idx)
            def in_sii(px: float, py: float, _parts=parts) -> bool:
                return any(point_in_rings(r, px, py) for r in _parts)

            centroid_in = (sx0 <= ucx <= sx1 and sy0 <= ucy <= sy1) and in_sii(ucx, ucy)
            frac_s_in_u = sample_fraction((sx0, sy0, sx1, sy1), in_sii, in_user, grid_n=10)
            frac_u_in_s = sample_fraction((ux0, uy0, ux1, uy1), in_user, in_sii, grid_n=10)

            if frac_s_in_u >= MIN_OVERLAP_FRAC:
                matched_ids.append((s_idx, "SOLAPAMIENTO_SII", frac_s_in_u))
            elif frac_u_in_s >= MIN_OVERLAP_FRAC:
                matched_ids.append((s_idx, "DENTRO_DE_SII", frac_u_in_s))
            elif centroid_in:
                matched_ids.append((s_idx, "CENTROIDE", max(frac_s_in_u, frac_u_in_s)))

        # Ordenar por mayor coincidencia (y preferir roles con buena fracción)
        if matched_ids:
            metodo_global = "MULTI_ROL" if len(matched_ids) > 1 else matched_ids[0][1]
            if len(matched_ids) > 1:
                multi_rol_count += 1
            stats[metodo_global] += 1
            for s_idx, met, score in matched_ids:
                sii_annotations[s_idx].append((item, met, score))
            roles_str = ", ".join(sii.prop_info(s_idx)["rol_completo"] for s_idx, _, _ in matched_ids)
            comunas_str = ", ".join(sorted({sii.prop_info(s_idx)["comuna"] for s_idx, _, _ in matched_ids}))
            dirs_str = " | ".join(dict.fromkeys(sii.prop_info(s_idx)["direccion"] for s_idx, _, _ in matched_ids))
            avaluo_sum = sum(sii.prop_info(s_idx)["avaluo"] for s_idx, _, _ in matched_ids)
            area_sii_sum = sum(sii.prop_info(s_idx)["area_m2"] for s_idx, _, _ in matched_ids)
            csv_rows.append([
                item["folder"],
                item["name"],
                metodo_global,
                str(len(matched_ids)),
                roles_str,
                comunas_str,
                dirs_str,
                str(avaluo_sum),
                f"{area_sii_sum:.0f}",
                f"{item['area_m2']:.0f}",
                "0.0",
                item["desc_text"],
                " | ".join(item["links"]),
            ])
        else:
            # Respaldo: buscar el polígono SII más cercano al centroide (<= 60 m)
            near_cands = sii.candidates_bbox(
                ucx - MAX_NEAREST_DIST_M,
                ucy - MAX_NEAREST_DIST_M,
                ucx + MAX_NEAREST_DIST_M,
                ucy + MAX_NEAREST_DIST_M,
            )
            best_near: tuple[float, int] | None = None
            for s_idx in near_cands:
                for rings in sii.prop_parts(s_idx):
                    d = dist_point_to_ring(ucx, ucy, rings[0])
                    if d <= MAX_NEAREST_DIST_M and (best_near is None or d < best_near[0]):
                        best_near = (d, s_idx)

            if best_near is not None:
                dist_m, s_idx = best_near
                stats["CERCANO"] += 1
                sii_annotations[s_idx].append((item, f"CERCANO ({dist_m:.1f} m)", dist_m))
                info = sii.prop_info(s_idx)
                csv_rows.append([
                    item["folder"],
                    item["name"],
                    "CERCANO",
                    "1",
                    info["rol_completo"],
                    info["comuna"],
                    info["direccion"],
                    str(info["avaluo"]),
                    f"{info['area_m2']:.0f}",
                    f"{item['area_m2']:.0f}",
                    f"{dist_m:.1f}",
                    item["desc_text"],
                    " | ".join(item["links"]),
                ])
            else:
                stats["SIN_COINCIDENCIA"] += 1
                unmatched.append(item)
                csv_rows.append([
                    item["folder"],
                    item["name"],
                    "SIN_COINCIDENCIA",
                    "0",
                    "",
                    "",
                    "",
                    "0",
                    "0",
                    f"{item['area_m2']:.0f}",
                    "",
                    item["desc_text"],
                    " | ".join(item["links"]),
                ])

    # Preparar lista de roles agrupados por cada polígono manual para mostrarlos en el popup
    user_roles_map: dict[int, list[str]] = defaultdict(list)
    for s_idx, anns in sii_annotations.items():
        rol = sii.prop_info(s_idx)["rol"]
        for item, _, _ in anns:
            if rol not in user_roles_map[item["uid"]]:
                user_roles_map[item["uid"]].append(rol)

    # Agrupar polígonos SII enriquecidos por la carpeta principal del primer match
    folders_out: dict[str, list[tuple[int, list[tuple[dict, str, float]]]]] = defaultdict(list)
    for s_idx, anns in sii_annotations.items():
        folder = anns[0][0]["folder"]
        folders_out[folder].append((s_idx, anns))

    # Escribir CSV de auditoría (UTF-8 con BOM para Excel en español)
    with open(ARCHIVO_CSV_SALIDA, "w", encoding="utf-8-sig", newline="") as fcsv:
        w = csv.writer(fcsv, delimiter=";")
        w.writerow([
            "Carpeta", "Nombre_Manual", "Metodo_Cruce", "Cant_Roles_SII",
            "Roles_SII_Completos", "Comunas", "Direcciones_SII", "Avaluo_Total_Sum",
            "Area_SII_m2", "Area_Manual_m2", "Distancia_m", "Comentarios_Valores", "Links",
        ])
        w.writerows(csv_rows)

    # Escribir KMZ enriquecido con tu estructura de carpetas
    def style_id_for(folder: str) -> str:
        return "st_" + re.sub(r"[^a-zA-Z0-9_]", "_", folder)

    all_folder_names = list(folders_out.keys())
    if unmatched:
        all_folder_names.append("Sin coincidencia SII")

    with tempfile.TemporaryDirectory() as tmpdir:
        kml_path = Path(tmpdir) / "doc.kml"
        with open(kml_path, "w", encoding="utf-8") as fk:
            fk.write('<?xml version="1.0" encoding="UTF-8"?>\n')
            fk.write('<kml xmlns="http://www.opengis.net/kml/2.2">\n<Document>\n')
            fk.write("<name>Propiedades SII Enriquecidas</name>\n")
            fk.write(
                "<description>Polígonos oficiales del SII enriquecidos con los nombres, dueños, "
                "comentarios, valores y links de Propiedades.kml.</description>\n"
            )

            for fname in all_folder_names:
                borde, relleno = COLORES_CARPETA.get(fname, ("ff00aaff", "5500aaff"))
                fk.write(
                    f'<Style id="{style_id_for(fname)}">'
                    f"<LineStyle><color>{borde}</color><width>2.0</width></LineStyle>"
                    f"<PolyStyle><color>{relleno}</color><fill>1</fill><outline>1</outline></PolyStyle>"
                    "</Style>\n"
                )

            # Carpetas con polígonos SII oficiales
            for fname in sorted(folders_out.keys()):
                entries = folders_out[fname]
                sid = style_id_for(fname)
                fk.write(f"<Folder><name>{limpiar_xml(fname)} ({len(entries)})</name>\n")
                for s_idx, anns in entries:
                    info = sii.prop_info(s_idx)
                    main_item, main_met, _ = anns[0]
                    nombres_unicos = list(dict.fromkeys(a[0]["name"] for a in anns))
                    titulo = f"{' / '.join(nombres_unicos)} [{info['rol']}]"

                    # Armar popup HTML preservando descripciones/links/valores originales
                    bloques_usuario = []
                    for it, met, _ in anns:
                        agrupados = user_roles_map[it["uid"]]
                        agrup_txt = (
                            f"<br/><b>Roles en tu polígono ({len(agrupados)}):</b> {limpiar_xml(', '.join(agrupados))}"
                            if len(agrupados) > 1
                            else ""
                        )
                        desc_block = f"<div style='margin-top:4px;'>{it['desc_html']}</div>" if it["desc_html"] else ""
                        bloques_usuario.append(
                            f"<div style='padding:5px;border-left:3px solid #2b6cb0;margin-bottom:6px;background:#f7fafc;'>"
                            f"<b>{limpiar_xml(it['name'])}</b> <i>({limpiar_xml(it['folder'])})</i>"
                            f"<br/><span style='color:#555;font-size:11px;'>Cruce: {limpiar_xml(met)}</span>"
                            f"{agrup_txt}"
                            f"{desc_block}</div>"
                        )

                    desc_html = (
                        "<div style='font-family:Arial,sans-serif;font-size:12px;max-width:420px;'>"
                        f"<h3 style='margin:0 0 6px 0;'>{limpiar_xml(' / '.join(nombres_unicos))} — ROL {limpiar_xml(info['rol'])}</h3>"
                        f"{''.join(bloques_usuario)}"
                        "<table border='1' cellspacing='0' cellpadding='4' style='border-collapse:collapse;border-color:#ccc;width:100%;'>"
                        f"<tr><td><b>Comuna</b></td><td>{limpiar_xml(info['comuna'])} ({info['com_code']})</td></tr>"
                        f"<tr><td><b>ROL SII completo</b></td><td>{limpiar_xml(info['rol_completo'])}</td></tr>"
                        f"<tr><td><b>Superficie SII</b></td><td>{limpiar_xml(formatear_area(info['area_m2']))}</td></tr>"
                        f"<tr><td><b>Dirección SII</b></td><td>{limpiar_xml(info['direccion'])}</td></tr>"
                        f"<tr><td><b>Destino</b></td><td>{limpiar_xml(info['destino'])}</td></tr>"
                        f"<tr><td><b>Avalúo total</b></td><td>{limpiar_xml(formatear_clp(info['avaluo']))}</td></tr>"
                        f"<tr><td><b>Periodo</b></td><td>{limpiar_xml(info['periodo'])}</td></tr>"
                        f"<tr><td><b>Bien común</b></td><td>{limpiar_xml(info['bien_comun'])}</td></tr>"
                        "</table></div>"
                    )

                    geom_xml = polygon_kml_from_sii_parts(
                        sii.prop_parts(s_idx), sii.origin_mx, sii.origin_my
                    )
                    fk.write(
                        f"<Placemark><name>{limpiar_xml(titulo)}</name>"
                        f"<styleUrl>#{sid}</styleUrl>"
                        f"<description><![CDATA[{desc_html}]]></description>"
                        f"{geom_xml}</Placemark>\n"
                    )
                fk.write("</Folder>\n")

            # Carpeta de respaldo para propiedades fuera de cobertura SII o > 60 m
            if unmatched:
                sid = style_id_for("Sin coincidencia SII")
                fk.write(f"<Folder><name>Sin coincidencia SII ({len(unmatched)})</name>\n")
                for it in unmatched:
                    desc_html = (
                        "<div style='font-family:Arial,sans-serif;font-size:12px;'>"
                        f"<h3 style='margin:0 0 6px 0;'>{limpiar_xml(it['name'])}</h3>"
                        f"<b>Carpeta original:</b> {limpiar_xml(it['folder'])}<br/>"
                        f"<b>Estado:</b> Sin polígono SII en la cobertura cargada (&gt; {MAX_NEAREST_DIST_M:.0f} m)<br/>"
                        f"<b>Superficie dibujada:</b> {limpiar_xml(formatear_area(it['area_m2']))}"
                        f"{('<hr/>' + it['desc_html']) if it['desc_html'] else ''}"
                        "</div>"
                    )
                    geom_xml = polygon_kml_from_ll(it["rings_ll"])
                    fk.write(
                        f"<Placemark><name>{limpiar_xml(it['name'])}</name>"
                        f"<styleUrl>#{sid}</styleUrl>"
                        f"<description><![CDATA[{desc_html}]]></description>"
                        f"{geom_xml}</Placemark>\n"
                    )
                fk.write("</Folder>\n")

            fk.write("</Document>\n</kml>\n")

        with zipfile.ZipFile(
            ARCHIVO_KMZ_SALIDA, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9
        ) as kmz:
            kmz.write(kml_path, arcname="doc.kml")

    exportar_notas_bin(sii_annotations, user_roles_map, ARCHIVO_NOTAS_BIN)

    size_kb = ARCHIVO_KMZ_SALIDA.stat().st_size / 1024.0
    print("\n=== RESUMEN DEL CRUCE ===")
    print(f"Polígonos manuales procesados: {len(user_items)}")
    for k, v in sorted(stats.items()):
        print(f"  - {k}: {v}")
    print(f"Polígonos SII únicos enriquecidos: {len(sii_annotations)}")
    print(f"Polígonos manuales agrupados (multi-ROL): {multi_rol_count}")
    print(f"KMZ generado: {ARCHIVO_KMZ_SALIDA} ({size_kb:.1f} KB)")
    print(f"CSV auditoría: {ARCHIVO_CSV_SALIDA}")


if __name__ == "__main__":
    main()
