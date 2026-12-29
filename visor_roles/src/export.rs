//! Exportador nativo filtrado a **Excel (`.xlsx` OOXML)**, **KMZ** y **KML**.
//!
//! Exporta **exactamente** las propiedades que cumplen los filtros activos del visor,
//! deduplicando avalúos/conteos cuando un mismo ROL SII tiene múltiples polígonos.

use crate::catastro::CatastroFilterIndex;
use crate::chile::region_for_comuna;
use crate::clima::ClimaStore;
use crate::data::{destino_nombre, Dataset};
use crate::edits::UserEdits;
use crate::entorno::EntornoStore;
use crate::geo::mercator_to_lonlat;
use crate::suelos::{format_soil_label, SoilStore};
use crate::terreno::TerrenoStore;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Xlsx,
    Kmz,
    Kml,
}

fn xml_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c == '\t' || c == '\n' || c == '\r' || (c as u32) >= 0x20 => out.push(c),
            _ => {}
        }
    }
    out
}

fn xml_esc_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c if c == '\t' || c == '\n' || c == '\r' || (c as u32) >= 0x20 => out.push(c),
            _ => {}
        }
    }
    out
}

fn col_letter(idx_0: usize) -> String {
    let mut n = idx_0 + 1;
    let mut out = Vec::new();
    while n > 0 {
        let rem = (n - 1) % 26;
        out.push((b'A' + rem as u8) as char);
        n = (n - 1) / 26;
    }
    out.into_iter().rev().collect()
}

fn styles_xml() -> &'static str {
    concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<numFmts count="3">"#,
        r##"<numFmt numFmtId="164" formatCode="#,##0"/>"##,
        r##"<numFmt numFmtId="165" formatCode="$#,##0"/>"##,
        r##"<numFmt numFmtId="166" formatCode="0.00"/>"##,
        r#"</numFmts>"#,
        r#"<fonts count="3">"#,
        r#"<font><sz val="10"/><name val="Calibri"/></font>"#,
        r#"<font><b/><sz val="10"/><color rgb="FFFFFFFF"/><name val="Calibri"/></font>"#,
        r#"<font><u/><sz val="10"/><color rgb="FF0563C1"/><name val="Calibri"/></font>"#,
        r#"</fonts>"#,
        r#"<fills count="3">"#,
        r#"<fill><patternFill patternType="none"/></fill>"#,
        r#"<fill><patternFill patternType="gray125"/></fill>"#,
        r#"<fill><patternFill patternType="solid"><fgColor rgb="FF1E293B"/><bgColor indexed="64"/></patternFill></fill>"#,
        r#"</fills>"#,
        r#"<borders count="2">"#,
        r#"<border><left/><right/><top/><bottom/><diagonal/></border>"#,
        r#"<border><left/><right/><top/><bottom style="thin"><color rgb="FFCBD5E1"/></bottom><diagonal/></border>"#,
        r#"</borders>"#,
        r#"<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>"#,
        r#"<cellXfs count="6">"#,
        r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#,
        r#"<xf numFmtId="0" fontId="1" fillId="2" borderId="1" xfId="0" applyFont="1" applyFill="1" applyBorder="1"/>"#,
        r#"<xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#,
        r#"<xf numFmtId="165" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#,
        r#"<xf numFmtId="166" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#,
        r#"<xf numFmtId="0" fontId="2" fillId="0" borderId="0" xfId="0" applyFont="1"/>"#,
        r#"</cellXfs>"#,
        r#"</styleSheet>"#,
    )
}

fn write_str_cell(w: &mut impl Write, col: usize, row: usize, val: &str, style: u8) -> std::io::Result<()> {
    if val.is_empty() {
        return Ok(());
    }
    let rf = col_letter(col);
    if style == 0 {
        write!(w, r#"<c r="{rf}{row}" t="inlineStr"><is><t>{}</t></is></c>"#, xml_esc(val))
    } else {
        write!(w, r#"<c r="{rf}{row}" t="inlineStr" s="{style}"><is><t>{}</t></is></c>"#, xml_esc(val))
    }
}

fn write_num_cell(w: &mut impl Write, col: usize, row: usize, val: f64, style: u8) -> std::io::Result<()> {
    let rf = col_letter(col);
    write!(w, r#"<c r="{rf}{row}" s="{style}"><v>{val}</v></c>"#)
}

fn write_hyperlink_cell(
    w: &mut impl Write,
    col: usize,
    row: usize,
    url: &str,
    label: &str,
    style: u8,
) -> std::io::Result<()> {
    let rf = col_letter(col);
    let url_f = xml_esc_text(&url.replace('"', "\"\""));
    let lbl_f = xml_esc_text(&label.replace('"', "\"\""));
    let lbl_v = xml_esc(label);
    write!(
        w,
        r#"<c r="{rf}{row}" t="str" s="{style}"><f>HYPERLINK("{url_f}","{lbl_f}")</f><v>{lbl_v}</v></c>"#
    )
}

/// Exporta las propiedades `indices` filtradas a `.xlsx` (2 hojas: `Predios Filtrados` y `Resumen`).
pub struct ExtraExportStores<'a> {
    pub suelos: &'a SoilStore,
    pub clima: &'a ClimaStore,
}

#[allow(clippy::too_many_arguments)]
pub fn export_xlsx(
    output: &Path,
    indices: &[u32],
    dataset: &Dataset,
    edits: &UserEdits,
    catastro_idx: &CatastroFilterIndex,
    entorno: &EntornoStore,
    terreno: &TerrenoStore,
    extras: &ExtraExportStores<'_>,
    has_ruts: bool,
    rut_lookup: impl Fn(u32) -> Option<String>,
    owner_and_folder: impl Fn(u32) -> (String, String),
) -> Result<usize, String> {
    if let Some(parent) = output.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = File::create(output).map_err(|e| format!("No se pudo crear {}: {e}", output.display()))?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("[Content_Types].xml", opts).map_err(|e| format!("{e}"))?;
    zip.write_all(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
            r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>"#,
            r#"<Default Extension="xml" ContentType="application/xml"/>"#,
            r#"<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
            r#"<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>"#,
            r#"<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#,
            r#"<Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#,
            r#"</Types>"#,
        ).as_bytes()
    ).map_err(|e| format!("{e}"))?;

    zip.start_file("_rels/.rels", opts).map_err(|e| format!("{e}"))?;
    zip.write_all(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>"#,
            r#"</Relationships>"#,
        ).as_bytes()
    ).map_err(|e| format!("{e}"))?;

    zip.start_file("xl/workbook.xml", opts).map_err(|e| format!("{e}"))?;
    zip.write_all(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
            r#"<sheets>"#,
            r#"<sheet name="Predios Filtrados" sheetId="1" r:id="rId1"/>"#,
            r#"<sheet name="Resumen" sheetId="2" r:id="rId2"/>"#,
            r#"</sheets></workbook>"#,
        ).as_bytes()
    ).map_err(|e| format!("{e}"))?;

    zip.start_file("xl/_rels/workbook.xml.rels", opts).map_err(|e| format!("{e}"))?;
    zip.write_all(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>"#,
            r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>"#,
            r#"</Relationships>"#,
        ).as_bytes()
    ).map_err(|e| format!("{e}"))?;

    zip.start_file("xl/styles.xml", opts).map_err(|e| format!("{e}"))?;
    zip.write_all(styles_xml().as_bytes()).map_err(|e| format!("{e}"))?;

    // Hoja 1: Predios Filtrados
    let mut headers: Vec<&'static str> = vec![
        "ROL del Predio",
        "Nombre",
        "Dirección",
        "Comuna",
        "Región",
        "Avalúo Fiscal (CLP)",
        "Superficie (ha)",
        "Superficie (m²)",
        "Frutales",
        "Google Maps",
    ];
    let mut widths: Vec<u16> = vec![15, 30, 36, 20, 24, 20, 16, 16, 28, 24];
    let inc_terreno = terreno.loaded_terreno;
    let inc_hidro = terreno.loaded_hidro;
    if inc_terreno {
        headers.extend_from_slice(&[
            "Altitud Med. (m)",
            "Pendiente Media (°)",
            "% Plano (<15°)",
            "Orientación",
        ]);
        widths.extend_from_slice(&[15, 16, 14, 12]);
    }
    if inc_hidro {
        headers.push("Dist. Río DGA (m)");
        widths.push(16);
    }
    let inc_suelos = extras.suelos.loaded;
    let inc_clima = true; // Referencial regional o Open-Meteo ERA5-Land descargado
    if inc_suelos {
        headers.push("Clase Suelo (CIREN)");
        widths.push(18);
    }
    if inc_clima {
        headers.extend_from_slice(&["Horas Frío (est.)", "Días Helada/año", "Heladas Tardías"]);
        widths.extend_from_slice(&[16, 16, 16]);
    }
    if has_ruts {
        headers.push("RUT Propietario");
        widths.push(16);
    }

    zip.start_file("xl/worksheets/sheet1.xml", opts).map_err(|e| format!("{e}"))?;
    write!(
        zip,
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews><cols>"#
    ).map_err(|e| format!("{e}"))?;
    for (i, w) in widths.iter().enumerate() {
        write!(zip, r#"<col min="{}" max="{}" width="{}" customWidth="1"/>"#, i + 1, i + 1, w)
            .map_err(|e| format!("{e}"))?;
    }
    zip.write_all(b"</cols><sheetData><row r=\"1\">").map_err(|e| format!("{e}"))?;
    for (c, h) in headers.iter().enumerate() {
        write_str_cell(&mut zip, c, 1, h, 1).map_err(|e| format!("{e}"))?;
    }
    zip.write_all(b"</row>").map_err(|e| format!("{e}"))?;

    // Agregación deduplicada por (región, comuna, destino) para hoja 2
    let mut agg: BTreeMap<(String, String, &'static str), (usize, f64, u64, u64)> = BTreeMap::new();
    let mut seen_rol: HashSet<String> = HashSet::with_capacity(indices.len());

    for (i, &idx) in indices.iter().enumerate() {
        let r = i + 2;
        let p = &dataset.props[idx as usize];
        let com = &dataset.comunas[p.comuna_idx as usize];
        let reg = region_for_comuna(com.code, &com.name);
        let reg_label = format!("{} - {}", reg.roman, reg.name);
        let rol_c = dataset.rol_completo(p);
        let rol_short = format!("{}-{}", p.manzana, p.predio);
        let dest_lbl = destino_nombre(dataset.destino_char(p));
        let geom_edit = edits.geoms.get(&rol_c);
        let area_m2 = geom_edit.map_or(p.area_m2, |ge| ge.area_m2) as f64;
        let area_ha = area_m2 / 10_000.0;
        let (owner, _folder) = owner_and_folder(idx);

        let contrib = if catastro_idx.loaded {
            catastro_idx
                .get(idx)
                .map_or(0u64, |cm| cm.contrib_semestral)
        } else {
            0
        };
        let frut_s = if entorno.loaded && entorno.props_aligned {
            entorno.frut_text(idx).unwrap_or("")
        } else {
            ""
        };

        let bb = geom_edit
            .map(|ge| [ge.bbox.0, ge.bbox.1, ge.bbox.2, ge.bbox.3])
            .unwrap_or(dataset.bboxes[idx as usize]);
        let (lon, lat) = mercator_to_lonlat(
            0.5 * (bb[0] as f64 + bb[2] as f64) + dataset.origin_mx,
            0.5 * (bb[1] as f64 + bb[3] as f64) + dataset.origin_my,
        );
        let gmaps_url = format!("https://www.google.com/maps/search/?api=1&query={lat:.6},{lon:.6}");

        write!(zip, r#"<row r="{r}">"#).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 0, r, &rol_short, 0).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 1, r, &owner, 0).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 2, r, dataset.direccion(p), 0).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 3, r, &com.name, 0).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 4, r, &reg_label, 0).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 5, r, p.avaluo as f64, 3).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 6, r, (area_ha * 10000.0).round() / 10000.0, 4).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 7, r, area_m2.round(), 2).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 8, r, frut_s, 0).map_err(|e| format!("{e}"))?;
        write_hyperlink_cell(&mut zip, 9, r, &gmaps_url, "Abrir en Google Maps", 5).map_err(|e| format!("{e}"))?;
        let mut next_col = 10usize;
        if inc_terreno {
            if let Some(st) = terreno.prop(idx) {
                write_num_cell(&mut zip, next_col, r, st.alt_med_m as f64, 2).map_err(|e| format!("{e}"))?;
                write_num_cell(&mut zip, next_col + 1, r, st.pend_deg() as f64, 4).map_err(|e| format!("{e}"))?;
                write_num_cell(&mut zip, next_col + 2, r, st.pct_menor_15 as f64, 2).map_err(|e| format!("{e}"))?;
                write_str_cell(&mut zip, next_col + 3, r, st.orient_label(), 0).map_err(|e| format!("{e}"))?;
            }
            next_col += 4;
        }
        if inc_hidro {
            if let Some(dm) = terreno.dist_rio(idx) {
                write_num_cell(&mut zip, next_col, r, dm as f64, 2).map_err(|e| format!("{e}"))?;
            }
            next_col += 1;
        }
        if inc_suelos {
            let sc = extras.suelos.get(idx);
            if sc.class > 0 {
                write_str_cell(&mut zip, next_col, r, &format_soil_label(sc), 0).map_err(|e| format!("{e}"))?;
            }
            next_col += 1;
        }
        if inc_clima {
            let elev = if inc_terreno {
                terreno.prop(idx).map(|s| s.alt_med_m as f32)
            } else {
                None
            };
            let ce = extras.clima.estimate(lat, lon, elev, &com.name);
            write_num_cell(&mut zip, next_col, r, ce.hf_base7.round() as f64, 2).map_err(|e| format!("{e}"))?;
            write_num_cell(&mut zip, next_col + 1, r, ((ce.frost_days_yr * 10.0).round() / 10.0) as f64, 4).map_err(|e| format!("{e}"))?;
            write_num_cell(&mut zip, next_col + 2, r, ((ce.late_frost_days * 10.0).round() / 10.0) as f64, 4).map_err(|e| format!("{e}"))?;
            next_col += 3;
        }
        if has_ruts {
            if let Some(rut_s) = rut_lookup(idx) {
                write_str_cell(&mut zip, next_col, r, &rut_s, 0).map_err(|e| format!("{e}"))?;
            }
        }
        zip.write_all(b"</row>").map_err(|e| format!("{e}"))?;

        let entry = agg
            .entry((reg_label, com.name.clone(), dest_lbl))
            .or_insert((0, 0.0, 0, 0));
        entry.1 += area_ha;
        if seen_rol.insert(rol_c) {
            entry.0 += 1;
            entry.2 += p.avaluo;
            entry.3 += contrib;
        }
    }

    let last_col = col_letter(headers.len() - 1);
    let last_row = indices.len() + 1;
    write!(
        zip,
        r#"</sheetData><autoFilter ref="A1:{last_col}{last_row}"/></worksheet>"#
    ).map_err(|e| format!("{e}"))?;

    // Hoja 2: Resumen ejecutivo por Región / Comuna / Destino
    let sum_headers = [
        "Región", "Comuna", "Destino SII", "Roles Únicos",
        "Superficie Total (ha)", "Avalúo Total (CLP)", "Contrib. Semestral Total (CLP)",
    ];
    let sum_widths = [24, 18, 22, 14, 20, 22, 26];
    zip.start_file("xl/worksheets/sheet2.xml", opts).map_err(|e| format!("{e}"))?;
    write!(
        zip,
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews><cols>"#
    ).map_err(|e| format!("{e}"))?;
    for (i, w) in sum_widths.iter().enumerate() {
        write!(zip, r#"<col min="{}" max="{}" width="{}" customWidth="1"/>"#, i + 1, i + 1, w)
            .map_err(|e| format!("{e}"))?;
    }
    zip.write_all(b"</cols><sheetData><row r=\"1\">").map_err(|e| format!("{e}"))?;
    for (c, h) in sum_headers.iter().enumerate() {
        write_str_cell(&mut zip, c, 1, h, 1).map_err(|e| format!("{e}"))?;
    }
    zip.write_all(b"</row>").map_err(|e| format!("{e}"))?;
    for (i, ((reg_r, com_n, dest_l), (cnt, ha, av, ct))) in agg.iter().enumerate() {
        let r = i + 2;
        write!(zip, r#"<row r="{r}">"#).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 0, r, reg_r, 0).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 1, r, com_n, 0).map_err(|e| format!("{e}"))?;
        write_str_cell(&mut zip, 2, r, dest_l, 0).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 3, r, *cnt as f64, 2).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 4, r, (ha * 100.0).round() / 100.0, 4).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 5, r, *av as f64, 3).map_err(|e| format!("{e}"))?;
        write_num_cell(&mut zip, 6, r, *ct as f64, 3).map_err(|e| format!("{e}"))?;
        zip.write_all(b"</row>").map_err(|e| format!("{e}"))?;
    }
    let s_last_row = agg.len() + 1;
    write!(zip, r#"</sheetData><autoFilter ref="A1:G{s_last_row}"/></worksheet>"#).map_err(|e| format!("{e}"))?;
    zip.finish().map_err(|e| format!("{e}"))?;
    Ok(indices.len())
}

fn write_kml_body(
    w: &mut impl Write,
    indices: &[u32],
    dataset: &Dataset,
    edits: &UserEdits,
    entorno: &EntornoStore,
    owner_and_folder: impl Fn(u32) -> (String, String),
) -> Result<usize, String> {
    let mut by_com: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for &idx in indices {
        let p = &dataset.props[idx as usize];
        let com_name = dataset.comunas[p.comuna_idx as usize].name.clone();
        by_com.entry(com_name).or_default().push(idx);
    }
    let palette = [
        ("ff2b39c0", "552b39c0"),
        ("ff0078e6", "550078e6"),
        ("ff00a838", "5500a838"),
        ("ffc85a17", "55c85a17"),
        ("ff8e24aa", "558e24aa"),
        ("ff00838f", "5500838f"),
    ];
    w.write_all(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<kml xmlns=\"http://www.opengis.net/kml/2.2\">\n<Document>\n<name>Roles Prediales SII (Exportaci\xc3\xb3n Filtrada)</name>\n"
    ).map_err(|e| format!("{e}"))?;
    for (ci, (cname, _)) in by_com.iter().enumerate() {
        let (ln, fl) = palette[ci % palette.len()];
        let sid = format!("st_{}", cname.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        write!(
            w,
            "<Style id=\"{sid}\"><LineStyle><color>{ln}</color><width>1.4</width></LineStyle><PolyStyle><color>{fl}</color><fill>1</fill><outline>1</outline></PolyStyle></Style>\n"
        ).map_err(|e| format!("{e}"))?;
    }
    for (cname, idxs) in &by_com {
        let sid = format!("st_{}", cname.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        write!(w, "<Folder><name>{} ({})</name>\n", xml_esc(cname), idxs.len()).map_err(|e| format!("{e}"))?;
        for &idx in idxs {
            let p = &dataset.props[idx as usize];
            let rol_c = dataset.rol_completo(p);
            let rol_short = format!("{}-{}", p.manzana, p.predio);
            let (owner, folder) = owner_and_folder(idx);
            let title = if owner.is_empty() {
                rol_short.clone()
            } else {
                format!("{owner} [{rol_short}]")
            };
            let area_m2 = edits.geoms.get(&rol_c).map_or(p.area_m2, |ge| ge.area_m2);
            let rem_txt = entorno
                .remate_for_prop(idx)
                .map(|r| format!("<br/><b>Remate TGR:</b> {}", xml_esc(&r.expediente)))
                .unwrap_or_default();
            let desc = format!(
                "<b>ROL SII:</b> {}<br/><b>Comuna:</b> {}<br/><b>Carpeta:</b> {}<br/><b>Dueño/Nombre:</b> {}<br/><b>Destino:</b> {}<br/><b>Superficie:</b> {}<br/><b>Avalúo:</b> {}<br/><b>Dirección:</b> {}{}",
                xml_esc(&rol_c),
                xml_esc(cname),
                xml_esc(&folder),
                xml_esc(&owner),
                xml_esc(destino_nombre(dataset.destino_char(p))),
                xml_esc(&crate::data::formatear_area(area_m2)),
                xml_esc(&crate::data::formatear_clp(p.avaluo)),
                xml_esc(dataset.direccion(p)),
                rem_txt,
            );
            write!(
                w,
                "<Placemark><name>{}</name><styleUrl>#{sid}</styleUrl><description><![CDATA[{desc}]]></description>",
                xml_esc(&title)
            ).map_err(|e| format!("{e}"))?;

            if let Some(ge) = edits.geoms.get(&rol_c) {
                w.write_all(b"<Polygon><tessellate>1</tessellate><outerBoundaryIs><LinearRing><coordinates>").map_err(|e| format!("{e}"))?;
                for &(lon, lat) in &ge.ring_lonlat {
                    write!(w, "{lon:.6},{lat:.6} ").map_err(|e| format!("{e}"))?;
                }
                if let Some(&(lon, lat)) = ge.ring_lonlat.first() {
                    write!(w, "{lon:.6},{lat:.6}").map_err(|e| format!("{e}"))?;
                }
                w.write_all(b"</coordinates></LinearRing></outerBoundaryIs></Polygon>").map_err(|e| format!("{e}"))?;
            } else {
                let ps = p.poly_start as usize;
                let pe = ps + p.poly_count as usize;
                let multi = p.poly_count > 1;
                if multi {
                    w.write_all(b"<MultiGeometry>").map_err(|e| format!("{e}"))?;
                }
                for part in &dataset.polys[ps..pe] {
                    let rs = part.ring_start as usize;
                    let re = rs + part.ring_count as usize;
                    if rs >= re {
                        continue;
                    }
                    w.write_all(b"<Polygon><tessellate>1</tessellate>").map_err(|e| format!("{e}"))?;
                    for (ri, ring) in dataset.rings[rs..re].iter().enumerate() {
                        let tag = if ri == 0 { "outerBoundaryIs" } else { "innerBoundaryIs" };
                        write!(w, "<{tag}><LinearRing><coordinates>").map_err(|e| format!("{e}"))?;
                        let verts = dataset.ring_verts(ring);
                        for v in verts {
                            let (lon, lat) = mercator_to_lonlat(
                                v[0] as f64 + dataset.origin_mx,
                                v[1] as f64 + dataset.origin_my,
                            );
                            write!(w, "{lon:.6},{lat:.6} ").map_err(|e| format!("{e}"))?;
                        }
                        if let Some(v) = verts.first() {
                            let (lon, lat) = mercator_to_lonlat(
                                v[0] as f64 + dataset.origin_mx,
                                v[1] as f64 + dataset.origin_my,
                            );
                            write!(w, "{lon:.6},{lat:.6}").map_err(|e| format!("{e}"))?;
                        }
                        write!(w, "</coordinates></LinearRing></{tag}>").map_err(|e| format!("{e}"))?;
                    }
                    w.write_all(b"</Polygon>").map_err(|e| format!("{e}"))?;
                }
                if multi {
                    w.write_all(b"</MultiGeometry>").map_err(|e| format!("{e}"))?;
                }
            }
            w.write_all(b"</Placemark>\n").map_err(|e| format!("{e}"))?;
        }
        w.write_all(b"</Folder>\n").map_err(|e| format!("{e}"))?;
    }
    w.write_all(b"</Document>\n</kml>\n").map_err(|e| format!("{e}"))?;
    Ok(indices.len())
}

pub fn export_kml_or_kmz(
    output: &Path,
    as_kmz: bool,
    indices: &[u32],
    dataset: &Dataset,
    edits: &UserEdits,
    entorno: &EntornoStore,
    owner_and_folder: impl Fn(u32) -> (String, String),
) -> Result<usize, String> {
    if let Some(parent) = output.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = File::create(output).map_err(|e| format!("No se pudo crear {}: {e}", output.display()))?;
    if as_kmz {
        let mut zip = ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("doc.kml", opts).map_err(|e| format!("{e}"))?;
        let n = write_kml_body(&mut zip, indices, dataset, edits, entorno, owner_and_folder)?;
        zip.finish().map_err(|e| format!("{e}"))?;
        Ok(n)
    } else {
        let mut w = BufWriter::with_capacity(256 * 1024, file);
        let n = write_kml_body(&mut w, indices, dataset, edits, entorno, owner_and_folder)?;
        w.flush().map_err(|e| format!("{e}"))?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn col_letters_wrap_correctly() {
        assert_eq!(col_letter(0), "A");
        assert_eq!(col_letter(25), "Z");
        assert_eq!(col_letter(26), "AA");
    }

    #[test]
    fn xml_esc_escapes_specials() {
        assert_eq!(xml_esc("A & <B> \"C\""), "A &amp; &lt;B&gt; &quot;C&quot;");
    }

    #[test]
    fn hyperlink_cell_escapes_url_and_uses_hyperlink_formula() {
        let mut buf = Vec::new();
        write_hyperlink_cell(
            &mut buf,
            9,
            2,
            "https://www.google.com/maps/search/?api=1&query=-35.845000,-71.595000",
            "Abrir en \"Google\" & Maps",
            5,
        )
        .unwrap();
        let xml = String::from_utf8(buf).unwrap();
        assert_eq!(
            xml,
            r#"<c r="J2" t="str" s="5"><f>HYPERLINK("https://www.google.com/maps/search/?api=1&amp;query=-35.845000,-71.595000","Abrir en ""Google"" &amp; Maps")</f><v>Abrir en &quot;Google&quot; &amp; Maps</v></c>"#
        );
    }

    #[test]
    fn styles_xml_has_hyperlink_style() {
        let s = styles_xml();
        assert!(s.contains(r#"<fonts count="3">"#));
        assert!(s.contains(r#"<cellXfs count="6">"#));
        assert!(s.contains(r#"<color rgb="FF0563C1"/>"#));
    }
}

