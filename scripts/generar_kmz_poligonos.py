"""
Convierte archivos GeoPackage de polígonos (*_POLIGONOS.gpkg) contenidos dentro
de archivos .zip en un único archivo KMZ con el polígono completo de cada propiedad.

Además cruza los datos de *_PUNTOS.gpkg (por COMUNA, MANZANA y PREDIO) para incluir
dirección, avalúo total y bien común en la ventana emergente de cada polígono.

Reproyecta automáticamente desde WGS 84 / UTM zona 19S (EPSG:32719) a
WGS 84 geográfico (EPSG:4326) usando Python puro, sin librerías externas.
"""

from __future__ import annotations

import math
import re
import sqlite3
import struct
import tempfile
import zipfile
from pathlib import Path
from xml.sax.saxutils import escape

# Carpeta donde están los archivos .zip (por defecto, la misma carpeta del script)
CARPETA_BASE = Path(__file__).resolve().parent.parent
CARPETA_ZIPS = CARPETA_BASE / "data" / "sii_zips"
ARCHIVO_SALIDA = CARPETA_BASE / "data" / "exports" / "roles_poligonos.kmz"

# Colores KML en formato AABBGGRR (transparencia, azul, verde, rojo)
# (borde opaco, relleno semitransparente)
PALETA_COLORES = [
    ("ff2b39c0", "552b39c0"),  # Rojo
    ("ff0078e6", "550078e6"),  # Naranjo
    ("ff00a838", "5500a838"),  # Verde
    ("ffc85a17", "55c85a17"),  # Azul
    ("ff8e24aa", "558e24aa"),  # Morado
    ("ff00838f", "5500838f"),  # Turquesa
]

# Constantes del elipsoide WGS 84 y proyección UTM zona 19S (EPSG:32719)
_WGS84_A = 6378137.0
_WGS84_F = 1.0 / 298.257223563
_WGS84_E2 = 2.0 * _WGS84_F - _WGS84_F * _WGS84_F
_WGS84_E4 = _WGS84_E2 * _WGS84_E2
_WGS84_E6 = _WGS84_E4 * _WGS84_E2
_WGS84_EP2 = _WGS84_E2 / (1.0 - _WGS84_E2)
_UTM_K0 = 0.9996
_UTM_E0 = 500000.0
_UTM_N0_SUR = 10000000.0
_UTM_LON0_19S = math.radians(-69.0)  # Meridiano central zona 19
_E1 = (1.0 - math.sqrt(1.0 - _WGS84_E2)) / (1.0 + math.sqrt(1.0 - _WGS84_E2))
_M_FACTOR = _WGS84_A * (1.0 - _WGS84_E2 / 4.0 - 3.0 * _WGS84_E4 / 64.0 - 5.0 * _WGS84_E6 / 256.0)
_MU_C1 = 3.0 * _E1 / 2.0 - 27.0 * (_E1**3) / 32.0
_MU_C2 = 21.0 * (_E1**2) / 16.0 - 55.0 * (_E1**4) / 32.0
_MU_C3 = 151.0 * (_E1**3) / 96.0
_MU_C4 = 1097.0 * (_E1**4) / 512.0

_GPKG_ENV_SIZES = {0: 0, 1: 32, 2: 48, 3: 48, 4: 64}
_CTRL_CHARS_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f]")


def utm19s_a_wgs84(este: float, norte: float) -> tuple[float, float]:
    """Convierte coordenadas UTM zona 19S (EPSG:32719) a (longitud, latitud) WGS 84."""
    x = este - _UTM_E0
    y = norte - _UTM_N0_SUR

    m = y / _UTM_K0
    mu = m / _M_FACTOR

    phi1 = (
        mu
        + _MU_C1 * math.sin(2.0 * mu)
        + _MU_C2 * math.sin(4.0 * mu)
        + _MU_C3 * math.sin(6.0 * mu)
        + _MU_C4 * math.sin(8.0 * mu)
    )

    sin_phi1 = math.sin(phi1)
    cos_phi1 = math.cos(phi1)
    tan_phi1 = math.tan(phi1)

    sin2 = sin_phi1 * sin_phi1
    denom = 1.0 - _WGS84_E2 * sin2
    n1 = _WGS84_A / math.sqrt(denom)
    r1 = _WGS84_A * (1.0 - _WGS84_E2) / (denom * math.sqrt(denom))
    t1 = tan_phi1 * tan_phi1
    c1 = _WGS84_EP2 * cos_phi1 * cos_phi1
    d = x / (n1 * _UTM_K0)
    d2 = d * d
    d3 = d2 * d
    d4 = d2 * d2
    d5 = d4 * d
    d6 = d4 * d2

    lat = phi1 - (n1 * tan_phi1 / r1) * (
        d2 / 2.0
        - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * _WGS84_EP2) * d4 / 24.0
        + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * _WGS84_EP2 - 3.0 * c1 * c1)
        * d6
        / 720.0
    )
    lon = _UTM_LON0_19S + (
        d
        - (1.0 + 2.0 * t1 + c1) * d3 / 6.0
        + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * _WGS84_EP2 + 24.0 * t1 * t1)
        * d5
        / 120.0
    ) / cos_phi1

    return math.degrees(lon), math.degrees(lat)


def area_anillo_m2(coords: list[tuple[float, float]]) -> float:
    """Calcula el área absoluta en m² de un anillo planar mediante la fórmula del cordón."""
    n = len(coords)
    if n < 3:
        return 0.0
    suma = 0.0
    for i in range(n - 1):
        x1, y1 = coords[i]
        x2, y2 = coords[i + 1]
        suma += x1 * y2 - x2 * y1
    return abs(suma) * 0.5


def parsear_gpkg_poligonos(blob: bytes) -> list[list[list[tuple[float, float]]]]:
    """
    Parsea un blob GeoPackage Binary (Polygon o MultiPolygon) y retorna:
    lista de polígonos -> lista de anillos (0 = exterior, 1+ = huecos) -> lista de (x, y).
    """
    if blob[:2] != b"GP":
        raise ValueError("Geometría GeoPackage inválida (encabezado GP ausente).")

    flags = blob[3]
    empty = (flags >> 4) & 0x01
    if empty:
        return []

    env_ind = (flags >> 1) & 0x07
    offset = 8 + _GPKG_ENV_SIZES[env_ind]

    def leer_poligono(buf: bytes, pos: int) -> tuple[list[list[tuple[float, float]]], int]:
        bo = "<" if buf[pos] == 1 else ">"
        pos += 1
        gtype = struct.unpack_from(bo + "I", buf, pos)[0]
        pos += 4
        if gtype != 3:
            raise ValueError(f"Tipo de subgeometría no soportado: {gtype}")
        n_rings = struct.unpack_from(bo + "I", buf, pos)[0]
        pos += 4
        anillos: list[list[tuple[float, float]]] = []
        for _ in range(n_rings):
            n_pts = struct.unpack_from(bo + "I", buf, pos)[0]
            pos += 4
            valores = struct.unpack_from(f"{bo}{n_pts * 2}d", buf, pos)
            pos += n_pts * 16
            anillos.append([(valores[i], valores[i + 1]) for i in range(0, len(valores), 2)])
        return anillos, pos

    bo = "<" if blob[offset] == 1 else ">"
    gtype = struct.unpack_from(bo + "I", blob, offset + 1)[0]

    if gtype == 3:  # Polygon
        anillos, _ = leer_poligono(blob, offset)
        return [anillos]
    if gtype == 6:  # MultiPolygon
        n_polys = struct.unpack_from(bo + "I", blob, offset + 5)[0]
        pos = offset + 9
        poligonos: list[list[list[tuple[float, float]]]] = []
        for _ in range(n_polys):
            anillos, pos = leer_poligono(blob, pos)
            poligonos.append(anillos)
        return poligonos

    raise ValueError(f"Tipo de geometría WKB no soportado: {gtype}")


def normalizar_id(valor: object) -> str:
    """Normaliza COMUNA/MANZANA/PREDIO (int, float o text) a texto comparable."""
    if valor is None:
        return ""
    try:
        return str(int(float(str(valor).strip())))
    except ValueError:
        return str(valor).strip()


def limpiar_xml(valor: object) -> str:
    """Convierte a texto, elimina caracteres de control y escapa caracteres XML."""
    if valor is None:
        return ""
    texto = _CTRL_CHARS_RE.sub("", str(valor)).strip()
    return escape(texto, {'"': "&quot;", "'": "&apos;"})


def formatear_avaluo(valor: object) -> str:
    """Formatea el avalúo total en pesos chilenos."""
    if valor is None or str(valor).strip() == "":
        return "Sin dato"
    try:
        numero = int(float(str(valor)))
        return f"${numero:,.0f}".replace(",", ".")
    except ValueError:
        return str(valor)


def formatear_area(area_m2: float) -> str:
    """Formatea la superficie aproximada en m² o hectáreas."""
    if area_m2 >= 10000:
        ha = area_m2 / 10000.0
        return f"{ha:,.2f} ha ({area_m2:,.0f} m²)".replace(",", "X").replace(".", ",").replace("X", ".")
    return f"{area_m2:,.0f} m²".replace(",", ".")


def obtener_info_tabla(conn: sqlite3.Connection) -> tuple[str, int]:
    """Obtiene el nombre de la tabla espacial y su SRS ID."""
    fila = conn.execute(
        "SELECT table_name, srs_id FROM gpkg_contents WHERE data_type = 'features' LIMIT 1"
    ).fetchone()
    if not fila:
        raise ValueError("No se encontró ninguna tabla de features en el GeoPackage.")
    return fila[0], int(fila[1])


def cargar_atributos_puntos(ruta_gpkg: Path) -> dict[tuple[str, str, str], dict[str, str]]:
    """Carga dirección, avalúo y bien común desde *_PUNTOS.gpkg indexados por (COMUNA, MANZANA, PREDIO)."""
    mapa: dict[tuple[str, str, str], dict[str, str]] = {}
    conn = sqlite3.connect(str(ruta_gpkg))
    try:
        tabla, _ = obtener_info_tabla(conn)
        consulta = f"""
            SELECT COMUNA, MANZANA, PREDIO, DIRECCION_PREDIAL, AVALUO_TOTAL,
                   COMUNA_BC, MANZANA_BC, PREDIO_BC
            FROM "{tabla}"
        """
        for comuna, manzana, predio, direccion, avaluo, com_bc, manz_bc, pred_bc in conn.execute(consulta):
            clave = (normalizar_id(comuna), normalizar_id(manzana), normalizar_id(predio))
            if clave not in mapa:
                bien_comun = (
                    f"{normalizar_id(com_bc)}-{normalizar_id(manz_bc)}-{normalizar_id(pred_bc)}"
                    if com_bc and manz_bc and pred_bc
                    else "No"
                )
                mapa[clave] = {
                    "DIRECCION": str(direccion or "Sin dirección").strip(),
                    "AVALUO": formatear_avaluo(avaluo),
                    "BIEN_COMUN": bien_comun,
                }
    finally:
        conn.close()
    return mapa


def construir_estilos(comunas: list[str]) -> str:
    """Genera estilos KML (borde + relleno semitransparente + ventana emergente) por comuna."""
    bloques: list[str] = []
    plantilla_globo = (
        "<![CDATA["
        "<div style='font-family:Arial,sans-serif;font-size:12px;'>"
        "<h3 style='margin:0 0 6px 0;'>ROL $[ROL]</h3>"
        "<table border='1' cellspacing='0' cellpadding='4' style='border-collapse:collapse;border-color:#ccc;'>"
        "<tr><td><b>Comuna</b></td><td>$[NOM_COMUNA] ($[COMUNA])</td></tr>"
        "<tr><td><b>ROL SII completo</b></td><td>$[ROL_COMPLETO]</td></tr>"
        "<tr><td><b>Superficie aprox.</b></td><td>$[AREA]</td></tr>"
        "<tr><td><b>Dirección</b></td><td>$[DIRECCION]</td></tr>"
        "<tr><td><b>Destino</b></td><td>$[DESTINO]</td></tr>"
        "<tr><td><b>Avalúo total</b></td><td>$[AVALUO]</td></tr>"
        "<tr><td><b>Periodo</b></td><td>$[PERIODO]</td></tr>"
        "<tr><td><b>Bien común</b></td><td>$[BIEN_COMUN]</td></tr>"
        "</table></div>]]>"
    )

    for idx, comuna in enumerate(comunas):
        color_borde, color_relleno = PALETA_COLORES[idx % len(PALETA_COLORES)]
        style_id = f"estilo_{re.sub(r'[^a-zA-Z0-9_]', '_', comuna)}"
        bloques.append(
            f'<Style id="{style_id}">'
            f"<LineStyle><color>{color_borde}</color><width>1.2</width></LineStyle>"
            f"<PolyStyle><color>{color_relleno}</color><fill>1</fill><outline>1</outline></PolyStyle>"
            f"<BalloonStyle><text>{plantilla_globo}</text></BalloonStyle>"
            "</Style>"
        )
    return "\n".join(bloques)


def formatear_coordenadas_kml(anillo_utm: list[tuple[float, float]], srs_id: int) -> str:
    """Convierte un anillo UTM 19S (o ya geográfico 4326) a cadena KML lon,lat."""
    partes: list[str] = []
    if srs_id == 32719:
        for e, n in anillo_utm:
            lon, lat = utm19s_a_wgs84(e, n)
            partes.append(f"{lon:.6f},{lat:.6f}")
    elif srs_id == 4326:
        for lon, lat in anillo_utm:
            partes.append(f"{lon:.6f},{lat:.6f}")
    else:
        raise ValueError(f"SRS ID no soportado: EPSG:{srs_id} (esperado 32719 o 4326).")
    return " ".join(partes)


def poligonos_a_kml(poligonos: list[list[list[tuple[float, float]]]], srs_id: int) -> tuple[str, float]:
    """Convierte una lista de polígonos a XML KML (<Polygon> o <MultiGeometry>) y calcula el área en m²."""
    area_total = 0.0
    fragmentos: list[str] = []

    for anillos in poligonos:
        if not anillos:
            continue
        area_total += area_anillo_m2(anillos[0])
        for hueco in anillos[1:]:
            area_total -= area_anillo_m2(hueco)

        ext_coords = formatear_coordenadas_kml(anillos[0], srs_id)
        xml_poly = (
            "<Polygon><tessellate>1</tessellate>"
            f"<outerBoundaryIs><LinearRing><coordinates>{ext_coords}</coordinates></LinearRing></outerBoundaryIs>"
        )
        for hueco in anillos[1:]:
            int_coords = formatear_coordenadas_kml(hueco, srs_id)
            xml_poly += (
                f"<innerBoundaryIs><LinearRing><coordinates>{int_coords}</coordinates></LinearRing></innerBoundaryIs>"
            )
        xml_poly += "</Polygon>"
        fragmentos.append(xml_poly)

    if not fragmentos:
        return "", 0.0
    if len(fragmentos) == 1:
        return fragmentos[0], max(area_total, 0.0)
    return f"<MultiGeometry>{''.join(fragmentos)}</MultiGeometry>", max(area_total, 0.0)


def generar_kmz_poligonos(carpeta_zips: Path, archivo_salida: Path) -> None:
    """Lee los *_POLIGONOS.gpkg dentro de los ZIP y escribe el archivo KMZ final."""
    zips = sorted(carpeta_zips.glob("*.zip"))
    if not zips:
        raise FileNotFoundError(f"No se encontraron archivos .zip en: {carpeta_zips}")

    comunas_info: list[tuple[str, str]] = []
    total_poligonos = 0

    with tempfile.TemporaryDirectory() as tmpdir:
        tmp_path = Path(tmpdir)
        ruta_kml = tmp_path / "doc.kml"
        ruta_cuerpo = tmp_path / "cuerpo.kml"

        # Escribimos primero el cuerpo por streaming para ahorrar memoria RAM
        with open(ruta_cuerpo, "w", encoding="utf-8") as fc:
            for ruta_zip in zips:
                print(f"Procesando {ruta_zip.name}...")
                with zipfile.ZipFile(ruta_zip, "r") as zf:
                    nombres = zf.namelist()
                    archivos_poli = [n for n in nombres if n.upper().endswith("_POLIGONOS.GPKG")]
                    archivos_puntos = [n for n in nombres if n.upper().endswith("_PUNTOS.GPKG")]

                    if not archivos_poli:
                        print(f"  (Sin archivos *_POLIGONOS.gpkg en {ruta_zip.name}, se omite)")
                        continue

                    # Cargar metadatos complementarios desde *_PUNTOS.gpkg (si existe)
                    atributos_puntos: dict[tuple[str, str, str], dict[str, str]] = {}
                    for np in archivos_puntos:
                        ruta_pt = Path(zf.extract(np, tmp_path))
                        atributos_puntos.update(cargar_atributos_puntos(ruta_pt))

                    for nombre_gpkg in archivos_poli:
                        ruta_gpkg = Path(zf.extract(nombre_gpkg, tmp_path))
                        conn = sqlite3.connect(str(ruta_gpkg))
                        try:
                            tabla, srs_id = obtener_info_tabla(conn)
                            if srs_id not in (32719, 4326):
                                raise ValueError(
                                    f"CRS no soportado en {nombre_gpkg}: EPSG:{srs_id}"
                                )

                            filas = conn.execute(
                                f"""
                                SELECT NOM_COMUNA, COMUNA, MANZANA, PREDIO,
                                       CODIGO_DESTINO, SEMESTRE, AGNO, geom
                                FROM "{tabla}"
                                WHERE geom IS NOT NULL
                                ORDER BY CAST(MANZANA AS INTEGER), CAST(PREDIO AS INTEGER)
                                """
                            ).fetchall()
                        finally:
                            conn.close()

                        if not filas:
                            continue

                        nom_comuna = str(filas[0][0] or Path(nombre_gpkg).stem).strip()
                        style_id = f"estilo_{re.sub(r'[^a-zA-Z0-9_]', '_', nom_comuna)}"
                        comunas_info.append((nom_comuna, style_id))

                        escritos_comuna = 0
                        fc.write("<Folder>\n")
                        fc.write(f"<name>{limpiar_xml(nom_comuna)} ({len(filas)})</name>\n")

                        for nom_com, comuna, manzana, predio, destino, semestre, agno, blob in filas:
                            poligonos = parsear_gpkg_poligonos(blob)
                            geom_kml, area_m2 = poligonos_a_kml(poligonos, srs_id)
                            if not geom_kml:
                                continue

                            com_n = normalizar_id(comuna)
                            manz_n = normalizar_id(manzana)
                            pred_n = normalizar_id(predio)
                            rol = f"{manz_n}-{pred_n}"
                            rol_completo = f"{com_n}-{manz_n}-{pred_n}"
                            periodo = (
                                f"{normalizar_id(semestre)}-{normalizar_id(agno)}"
                                if semestre is not None and agno is not None
                                else ""
                            )

                            extra = atributos_puntos.get((com_n, manz_n, pred_n), {})
                            direccion = extra.get("DIRECCION", "Sin dato")
                            avaluo = extra.get("AVALUO", "Sin dato")
                            bien_comun = extra.get("BIEN_COMUN", "No")
                            area_txt = formatear_area(area_m2)

                            rol_xml = limpiar_xml(rol)
                            fc.write(
                                f"<Placemark><name>{rol_xml}</name>"
                                f"<styleUrl>#{style_id}</styleUrl>"
                                "<ExtendedData>"
                                f'<Data name="ROL"><value>{rol_xml}</value></Data>'
                                f'<Data name="ROL_COMPLETO"><value>{limpiar_xml(rol_completo)}</value></Data>'
                                f'<Data name="COMUNA"><value>{limpiar_xml(com_n)}</value></Data>'
                                f'<Data name="NOM_COMUNA"><value>{limpiar_xml(nom_com)}</value></Data>'
                                f'<Data name="AREA"><value>{limpiar_xml(area_txt)}</value></Data>'
                                f'<Data name="DIRECCION"><value>{limpiar_xml(direccion)}</value></Data>'
                                f'<Data name="DESTINO"><value>{limpiar_xml(destino or "")}</value></Data>'
                                f'<Data name="AVALUO"><value>{limpiar_xml(avaluo)}</value></Data>'
                                f'<Data name="PERIODO"><value>{limpiar_xml(periodo)}</value></Data>'
                                f'<Data name="BIEN_COMUN"><value>{limpiar_xml(bien_comun)}</value></Data>'
                                "</ExtendedData>"
                                f"{geom_kml}"
                                "</Placemark>\n"
                            )
                            escritos_comuna += 1

                        fc.write("</Folder>\n")
                        total_poligonos += escritos_comuna
                        print(f"  -> {nom_comuna}: {escritos_comuna:,} polígonos (EPSG:{srs_id} -> WGS 84)".replace(",", "."))

        if total_poligonos == 0:
            raise RuntimeError("No se encontraron polígonos válidos.")

        estilos_kml = construir_estilos([c[0] for c in comunas_info])

        # Armar doc.kml final con cabecera + estilos + cuerpo
        with open(ruta_kml, "w", encoding="utf-8") as f:
            f.write('<?xml version="1.0" encoding="UTF-8"?>\n')
            f.write('<kml xmlns="http://www.opengis.net/kml/2.2">\n')
            f.write("<Document>\n")
            f.write("<name>Roles de Propiedades (Polígonos)</name>\n")
            f.write(
                "<description>Polígonos prediales completos con ROL (Manzana-Predio) "
                "extraídos desde GeoPackage SII.</description>\n"
            )
            f.write(estilos_kml + "\n")
            with open(ruta_cuerpo, "r", encoding="utf-8") as fc:
                for bloque in iter(lambda: fc.read(1024 * 1024), ""):
                    f.write(bloque)
            f.write("</Document>\n")
            f.write("</kml>\n")

        tamano_kml_mb = ruta_kml.stat().st_size / (1024 * 1024)
        with zipfile.ZipFile(
            archivo_salida, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6
        ) as kmz:
            kmz.write(ruta_kml, arcname="doc.kml")

    tamano_kmz_mb = archivo_salida.stat().st_size / (1024 * 1024)
    print(f"\nArchivo generado: {archivo_salida}")
    print(f"Total de propiedades (polígonos): {total_poligonos:,}".replace(",", "."))
    print(f"Tamaño KML interno: {tamano_kml_mb:.2f} MB")
    print(f"Tamaño KMZ final:   {tamano_kmz_mb:.2f} MB")


if __name__ == "__main__":
    generar_kmz_poligonos(CARPETA_ZIPS, ARCHIVO_SALIDA)
