"""Escritor OOXML `.xlsx` nativo en Python estándar (cero dependencias externas).

Soporta múltiples hojas, tipos numéricos reales, moneda CLP `$#,##0`, decimales,
encabezado fijo con estilo oscuro, autofiltro y ajuste automático de anchos.
"""

from __future__ import annotations

import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Sequence
from xml.sax.saxutils import escape


@dataclass(frozen=True, slots=True)
class XlsxSheet:
    name: str
    headers: Sequence[str]
    rows: Iterable[Sequence[object]]
    # style index per column: 0=texto, 2=entero #,##0, 3=moneda CLP, 4=decimal 0.00
    col_styles: Sequence[int] | None = None
    col_widths: Sequence[float] | None = None


def _col_letter(idx_0: int) -> str:
    n = idx_0 + 1
    out = ""
    while n > 0:
        n, rem = divmod(n - 1, 26)
        out = chr(65 + rem) + out
    return out


def _sanitize_sheet_name(name: str) -> str:
    for ch in r'[]:*?/\\':
        name = name.replace(ch, " ")
    return (name.strip() or "Hoja")[:31]


def _styles_xml() -> str:
    return (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        '<numFmts count="3">'
        '<numFmt numFmtId="164" formatCode="#,##0"/>'
        '<numFmt numFmtId="165" formatCode="$#,##0"/>'
        '<numFmt numFmtId="166" formatCode="0.00"/>'
        "</numFmts>"
        '<fonts count="2">'
        '<font><sz val="10"/><name val="Calibri"/></font>'
        '<font><b/><sz val="10"/><color rgb="FFFFFFFF"/><name val="Calibri"/></font>'
        "</fonts>"
        '<fills count="3">'
        '<fill><patternFill patternType="none"/></fill>'
        '<fill><patternFill patternType="gray125"/></fill>'
        '<fill><patternFill patternType="solid"><fgColor rgb="FF1E293B"/><bgColor indexed="64"/></patternFill></fill>'
        "</fills>"
        '<borders count="2">'
        "<border><left/><right/><top/><bottom/><diagonal/></border>"
        '<border><left/><right/><top/><bottom style="thin"><color rgb="FFCBD5E1"/></bottom><diagonal/></border>'
        "</borders>"
        '<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>'
        '<cellXfs count="5">'
        '<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>'
        '<xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1"/>'
        '<xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>'
        '<xf numFmtId="165" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>'
        '<xf numFmtId="166" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>'
        "</cellXfs>"
        "</styleSheet>"
    )


def _xml_text(s: str) -> str:
    cleaned = "".join(ch for ch in s if ch in ("\t", "\n", "\r") or ord(ch) >= 0x20)
    return escape(cleaned)


def _sheet_xml(sheet: XlsxSheet) -> bytes:
    ncols = len(sheet.headers)
    parts: list[str] = [
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>',
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">',
        '<sheetViews><sheetView workbookViewId="0">'
        '<pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/>'
        "</sheetView></sheetViews>",
    ]
    if sheet.col_widths:
        parts.append("<cols>")
        for i, w in enumerate(sheet.col_widths, start=1):
            parts.append(f'<col min="{i}" max="{i}" width="{w:.1f}" customWidth="1"/>')
        parts.append("</cols>")
    parts.append("<sheetData>")

    # Header row (style=1)
    parts.append('<row r="1">')
    for c_i, h in enumerate(sheet.headers):
        ref = f"{_col_letter(c_i)}1"
        parts.append(f'<c r="{ref}" t="inlineStr" s="1"><is><t>{_xml_text(str(h))}</t></is></c>')
    parts.append("</row>")

    row_num = 1
    for row in sheet.rows:
        row_num += 1
        parts.append(f'<row r="{row_num}">')
        for c_i, val in enumerate(row):
            ref = f"{_col_letter(c_i)}{row_num}"
            style = sheet.col_styles[c_i] if (sheet.col_styles and c_i < len(sheet.col_styles)) else 0
            if val is None or val == "":
                continue
            if isinstance(val, bool):
                parts.append(f'<c r="{ref}" t="inlineStr" s="{style}"><is><t>{"Sí" if val else "No"}</t></is></c>')
            elif isinstance(val, (int, float)):
                s_attr = f' s="{style}"' if style else ""
                parts.append(f'<c r="{ref}"{s_attr}><v>{val}</v></c>')
            else:
                s_attr = f' s="{style}"' if style else ""
                parts.append(
                    f'<c r="{ref}" t="inlineStr"{s_attr}><is><t>{_xml_text(str(val))}</t></is></c>'
                )
        parts.append("</row>")

    parts.append("</sheetData>")
    if ncols > 0 and row_num >= 1:
        last_col = _col_letter(ncols - 1)
        parts.append(f'<autoFilter ref="A1:{last_col}{row_num}"/>')
    parts.append("</worksheet>")
    return "".join(parts).encode("utf-8")


def write_xlsx(output_path: Path, sheets: Sequence[XlsxSheet]) -> None:
    """Escribe un archivo `.xlsx` válido con estilos, autofiltro y fila 1 congelada."""
    if not sheets:
        raise ValueError("Se requiere al menos una hoja para generar Excel.")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    safe_names = [_sanitize_sheet_name(s.name) for s in sheets]

    content_types = [
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>',
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">',
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>',
        '<Default Extension="xml" ContentType="application/xml"/>',
        '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>',
        '<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>',
    ]
    for i in range(1, len(sheets) + 1):
        content_types.append(
            f'<Override PartName="/xl/worksheets/sheet{i}.xml" '
            'ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
        )
    content_types.append("</Types>")

    root_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>'
        "</Relationships>"
    )

    wb_xml = [
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>',
        '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">',
        "<sheets>",
    ]
    wb_rels = [
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>',
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">',
        '<Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>',
    ]
    for i, nm in enumerate(safe_names, start=1):
        wb_xml.append(f'<sheet name="{escape(nm)}" sheetId="{i}" r:id="rId{i}"/>')
        wb_rels.append(
            f'<Relationship Id="rId{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" '
            f'Target="worksheets/sheet{i}.xml"/>'
        )
    wb_xml.append("</sheets></workbook>")
    wb_rels.append("</Relationships>")

    with zipfile.ZipFile(output_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        zf.writestr("[Content_Types].xml", "".join(content_types))
        zf.writestr("_rels/.rels", root_rels)
        zf.writestr("xl/workbook.xml", "".join(wb_xml))
        zf.writestr("xl/_rels/workbook.xml.rels", "".join(wb_rels))
        zf.writestr("xl/styles.xml", _styles_xml())
        for i, sh in enumerate(sheets, start=1):
            zf.writestr(f"xl/worksheets/sheet{i}.xml", _sheet_xml(sh))

