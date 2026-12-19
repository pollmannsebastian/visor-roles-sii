"""
Convierte archivos GeoPackage (*_PUNTOS.gpkg) contenidos dentro de archivos .zip
en un único archivo KMZ con todos los roles de propiedades agrupados por comuna.

No requiere librerías externas (solo biblioteca estándar de Python).
"""

from __future__ import annotations

import re
import sqlite3
import tempfile
import zipfile
from pathlib import Path
from xml.sax.saxutils import escape

# Carpeta donde están los archivos .zip (por defecto, la misma carpeta del script)
CARPETA_BASE = Path(__file__).resolve().parent.parent
CARPETA_ZIPS = CARPETA_BASE / "data" / "sii_zips"
ARCHIVO_SALIDA = CARPETA_BASE / "data" / "exports" / "roles_propiedades.kmz"

# Colores KML en formato AABBGGRR (transparencia, azul, verde, rojo)
PALETA_COLORES = [
    "ff2b39c0",  # Rojo
    "ff0078e6",  # Naranjo
    "ff00a838",  # Verde
    "ffc85a17",  # Azul
    "ff8e24aa",  # Morado
    "ff00838f",  # Turquesa
]

# Elimina caracteres de control no permitidos en XML 1.0
_CTRL_CHARS_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f]")


def limpiar_xml(valor: object) -> str:
    """Convierte a texto, elimina caracteres de control y escapa caracteres XML."""
    if valor is None:
        return ""
    texto = _CTRL_CHARS_RE.sub("", str(valor)).strip()
    return escape(texto, {'"': "&quot;", "'": "&apos;"})


def formatear_avaluo(valor: object) -> str:
    """Formatea el avalúo total en pesos chilenos con separador de miles."""
    if valor is None or str(valor).strip() == "":
        return "Sin dato"
    try:
        numero = int(float(str(valor)))
        return f"${numero:,.0f}".replace(",", ".")
    except ValueError:
        return str(valor)


def obtener_tabla_puntos(conn: sqlite3.Connection) -> str:
    """Obtiene el nombre de la tabla espacial desde los metadatos de GeoPackage."""
    fila = conn.execute(
        "SELECT table_name FROM gpkg_contents WHERE data_type = 'features' LIMIT 1"
    ).fetchone()
    if not fila:
        raise ValueError("No se encontró ninguna tabla de features en el GeoPackage.")
    return fila[0]


def construir_estilos(comunas: list[str]) -> str:
    """Genera estilos KML (ícono pequeño + plantilla de ventana emergente) por comuna."""
    bloques: list[str] = []
    plantilla_globo = (
        "<![CDATA["
        "<div style='font-family:Arial,sans-serif;font-size:12px;'>"
        "<h3 style='margin:0 0 6px 0;'>ROL $[ROL]</h3>"
        "<table border='1' cellspacing='0' cellpadding='4' style='border-collapse:collapse;border-color:#ccc;'>"
        "<tr><td><b>Comuna</b></td><td>$[NOM_COMUNA] ($[COMUNA])</td></tr>"
        "<tr><td><b>ROL SII completo</b></td><td>$[ROL_COMPLETO]</td></tr>"
        "<tr><td><b>Dirección</b></td><td>$[DIRECCION]</td></tr>"
        "<tr><td><b>Destino</b></td><td>$[DESTINO]</td></tr>"
        "<tr><td><b>Avalúo total</b></td><td>$[AVALUO]</td></tr>"
        "<tr><td><b>Periodo</b></td><td>$[PERIODO]</td></tr>"
        "<tr><td><b>Bien común</b></td><td>$[BIEN_COMUN]</td></tr>"
        "<tr><td><b>Coordenadas</b></td><td>$[LATITUD], $[LONGITUD]</td></tr>"
        "</table></div>]]>"
    )

    for idx, comuna in enumerate(comunas):
        color = PALETA_COLORES[idx % len(PALETA_COLORES)]
        style_id = f"estilo_{re.sub(r'[^a-zA-Z0-9_]', '_', comuna)}"
        bloques.append(
            f'<Style id="{style_id}">'
            f"<IconStyle><color>{color}</color><scale>0.55</scale>"
            "<Icon><href>http://maps.google.com/mapfiles/kml/shapes/placemark_circle.png</href></Icon>"
            "</IconStyle>"
            "<LabelStyle><scale>0.65</scale></LabelStyle>"
            f"<BalloonStyle><text>{plantilla_globo}</text></BalloonStyle>"
            "</Style>"
        )
    return "\n".join(bloques)


def generar_kmz(carpeta_zips: Path, archivo_salida: Path) -> None:
    """Lee los *_PUNTOS.gpkg dentro de los ZIP y escribe el archivo KMZ final."""
    zips = sorted(carpeta_zips.glob("*.zip"))
    if not zips:
        raise FileNotFoundError(f"No se encontraron archivos .zip en: {carpeta_zips}")

    datos_comunas: list[tuple[str, str, list[tuple]]] = []

    with tempfile.TemporaryDirectory() as tmpdir:
        tmp_path = Path(tmpdir)

        for ruta_zip in zips:
            print(f"Procesando {ruta_zip.name}...")
            with zipfile.ZipFile(ruta_zip, "r") as zf:
                archivos_puntos = [
                    nombre
                    for nombre in zf.namelist()
                    if nombre.upper().endswith("_PUNTOS.GPKG")
                ]
                if not archivos_puntos:
                    print(f"  (Sin archivos *_PUNTOS.gpkg en {ruta_zip.name}, se omite)")
                    continue

                for nombre_gpkg in archivos_puntos:
                    ruta_gpkg = Path(zf.extract(nombre_gpkg, tmp_path))
                    conn = sqlite3.connect(str(ruta_gpkg))
                    try:
                        tabla = obtener_tabla_puntos(conn)
                        filas = conn.execute(
                            f"""
                            SELECT
                                NOM_COMUNA, COMUNA, MANZANA, PREDIO,
                                DIRECCION_PREDIAL, CODIGO_DESTINO,
                                SEMESTRE, AGNO, AVALUO_TOTAL,
                                COMUNA_BC, MANZANA_BC, PREDIO_BC,
                                LATITUD, LONGITUD
                            FROM "{tabla}"
                            WHERE LATITUD IS NOT NULL AND LONGITUD IS NOT NULL
                            ORDER BY CAST(MANZANA AS INTEGER), CAST(PREDIO AS INTEGER)
                            """
                        ).fetchall()
                    finally:
                        conn.close()

                    if not filas:
                        continue

                    nom_comuna = str(filas[0][0] or Path(nombre_gpkg).stem).strip()
                    style_id = f"estilo_{re.sub(r'[^a-zA-Z0-9_]', '_', nom_comuna)}"
                    print(f"  -> {nom_comuna}: {len(filas):,} puntos".replace(",", "."))
                    datos_comunas.append((nom_comuna, style_id, filas))

    if not datos_comunas:
        raise RuntimeError("No se encontraron registros con coordenadas válidas.")

    total_puntos = 0
    estilos_kml = construir_estilos([c[0] for c in datos_comunas])

    # Escribir doc.kml en un archivo temporal y luego comprimirlo en el .kmz
    with tempfile.TemporaryDirectory() as tmpdir:
        ruta_kml = Path(tmpdir) / "doc.kml"
        with open(ruta_kml, "w", encoding="utf-8") as f:
            f.write('<?xml version="1.0" encoding="UTF-8"?>\n')
            f.write('<kml xmlns="http://www.opengis.net/kml/2.2">\n')
            f.write("<Document>\n")
            f.write("<name>Roles de Propiedades</name>\n")
            f.write(
                "<description>Puntos de propiedades con su ROL (Manzana-Predio) "
                "extraídos desde GeoPackage SII.</description>\n"
            )
            f.write(estilos_kml + "\n")

            for nom_comuna, style_id, filas in datos_comunas:
                f.write("<Folder>\n")
                f.write(f"<name>{limpiar_xml(nom_comuna)} ({len(filas)})</name>\n")

                for fila in filas:
                    (
                        nom_com,
                        comuna,
                        manzana,
                        predio,
                        direccion,
                        destino,
                        semestre,
                        agno,
                        avaluo,
                        com_bc,
                        manz_bc,
                        pred_bc,
                        lat,
                        lon,
                    ) = fila

                    try:
                        lat_f = float(lat)
                        lon_f = float(lon)
                    except (TypeError, ValueError):
                        continue

                    rol = f"{manzana}-{predio}"
                    rol_completo = f"{comuna}-{manzana}-{predio}"
                    periodo = f"{semestre}-{agno}" if semestre and agno else ""
                    bien_comun = (
                        f"{com_bc}-{manz_bc}-{pred_bc}"
                        if com_bc and manz_bc and pred_bc
                        else "No"
                    )
                    avaluo_txt = formatear_avaluo(avaluo)

                    rol_xml = limpiar_xml(rol)
                    com_xml = limpiar_xml(comuna)
                    nom_com_xml = limpiar_xml(nom_com)
                    rol_comp_xml = limpiar_xml(rol_completo)
                    dir_xml = limpiar_xml(direccion or "Sin dirección")
                    dest_xml = limpiar_xml(destino or "")
                    avaluo_xml = limpiar_xml(avaluo_txt)
                    periodo_xml = limpiar_xml(periodo)
                    bc_xml = limpiar_xml(bien_comun)

                    f.write(
                        f"<Placemark><name>{rol_xml}</name>"
                        f"<styleUrl>#{style_id}</styleUrl>"
                        "<ExtendedData>"
                        f'<Data name="ROL"><value>{rol_xml}</value></Data>'
                        f'<Data name="ROL_COMPLETO"><value>{rol_comp_xml}</value></Data>'
                        f'<Data name="COMUNA"><value>{com_xml}</value></Data>'
                        f'<Data name="NOM_COMUNA"><value>{nom_com_xml}</value></Data>'
                        f'<Data name="DIRECCION"><value>{dir_xml}</value></Data>'
                        f'<Data name="DESTINO"><value>{dest_xml}</value></Data>'
                        f'<Data name="AVALUO"><value>{avaluo_xml}</value></Data>'
                        f'<Data name="PERIODO"><value>{periodo_xml}</value></Data>'
                        f'<Data name="BIEN_COMUN"><value>{bc_xml}</value></Data>'
                        f'<Data name="LATITUD"><value>{lat_f:.7f}</value></Data>'
                        f'<Data name="LONGITUD"><value>{lon_f:.7f}</value></Data>'
                        "</ExtendedData>"
                        f"<Point><coordinates>{lon_f:.7f},{lat_f:.7f},0</coordinates></Point>"
                        "</Placemark>\n"
                    )
                    total_puntos += 1

                f.write("</Folder>\n")

            f.write("</Document>\n")
            f.write("</kml>\n")

        tamano_kml_mb = ruta_kml.stat().st_size / (1024 * 1024)
        with zipfile.ZipFile(
            archivo_salida, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9
        ) as kmz:
            kmz.write(ruta_kml, arcname="doc.kml")

    tamano_kmz_mb = archivo_salida.stat().st_size / (1024 * 1024)
    print(f"\nArchivo generado: {archivo_salida}")
    print(f"Total de propiedades (puntos): {total_puntos:,}".replace(",", "."))
    print(f"Tamaño KML interno: {tamano_kml_mb:.2f} MB")
    print(f"Tamaño KMZ final:   {tamano_kmz_mb:.2f} MB")


if __name__ == "__main__":
    generar_kmz(CARPETA_ZIPS, ARCHIVO_SALIDA)
