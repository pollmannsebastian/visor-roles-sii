//! Pipeline nacional en Rust de **Entorno Territorial (`ENV2BIN1` v3)** para Todo Chile:
//! - MINVU Límites Urbanos (Radio Urbano nacional) + Zonificación PRC regional + Áreas de Riesgo
//! - CIREN Catastro Frutícola (subcapas regionales `PRODUCTORES FRUTÍCOLAS`, 14 regiones)
//! - CONAF Uso de la Tierra y Humedales (subcapas regionales, 14 regiones)
//! - MMA Humedales Urbanos declarados (nacional)
//! - TGR Remates (`remates_tgr.csv` / `.tsv` / `.json`)
//!
//! Incluye cruce espacial paralelo con fallback para polígonos gigantes.

use crate::chile::{arcgis_region_tokens, lonlat_to_mercator, normalize_name, region_for_comuna};
use crate::data::Dataset;
use crate::entorno::{
    ENV_HAS_BOSQUE_NATIVO, ENV_HAS_FRUTAL, ENV_HAS_PLANTACION, ENV_HAS_USO_AGRICOLA,
    ENV_IN_HUMEDAL, ENV_IN_PRC_RIESGO, ENV_IN_URBANO, ENV_NEAR_HUMEDAL_200, ENV_EN_REMATE_TGR,
};
use crate::etl_sii::EtlProgress;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::time::Duration;
use zip::ZipArchive;

const MINVU_IPT_ROOT: &str = "https://geoide.minvu.cl/server/rest/services/IPT";
const MINVU_LU_NACIONAL: &str =
    "https://geoide.minvu.cl/server/rest/services/IPT/Limites_Urbanos/FeatureServer/0";
const CIREN_FRUT_ROOT: &str =
    "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/CATASTRO_FRUTICOLA/MapServer";
const CONAF_USO_ROOT: &str =
    "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/USO_DE_LA_TIERRA_CUT_CONAF/MapServer";
const MMA_HUM_ZIP: &str =
    "https://lineasdebasepublicas.mma.gob.cl/datos_abiertos/dataset/6f95dcf8-51fd-474c-b34e-79521e50a4cf/resource/cd03641d-ef56-4ab2-876e-4c19b1ebbcf1/download/humedales-urbanos_geojson.zip";

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn http_json(agent: &ureq::Agent, url: &str) -> Result<Value, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        let res = agent
            .get(url)
            .call()
            .map_err(|e| format!("{e}"))
            .and_then(|r| {
                let mut s = String::new();
                r.into_reader().read_to_string(&mut s).map_err(|e| format!("{e}"))?;
                serde_json::from_str::<Value>(&s).map_err(|e| format!("JSON inválido: {e}"))
            });
        match res {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = e;
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(1200 * (attempt + 1)));
                }
            }
        }
    }
    Err(last_err)
}

fn query_arcgis_all(
    agent: &ureq::Agent,
    layer_url: &str,
    where_clause: &str,
    out_fields: &str,
    return_geom: bool,
    page_size: usize,
    max_offset: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut all = Vec::new();
    let mut offset = 0usize;
    loop {
        let mut url = format!(
            "{}/query?where={}&outFields={}&returnGeometry={}&outSR=4326&resultOffset={}&resultRecordCount={}&f=json",
            layer_url.trim_end_matches('/'),
            urlencode(where_clause),
            urlencode(out_fields),
            if return_geom { "true" } else { "false" },
            offset,
            page_size
        );
        if return_geom {
            if let Some(mo) = max_offset {
                url.push_str("&maxAllowableOffset=");
                url.push_str(mo);
            }
        }
        let data = http_json(agent, &url)?;
        if data.get("error").is_some() {
            return Err(format!("ArcGIS error en {layer_url}: {}", data["error"]));
        }
        let batch = data
            .get("features")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let blen = batch.len();
        all.extend(batch);
        let exceeded = data
            .get("exceededTransferLimit")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if blen == 0 || (!exceeded && blen < page_size) {
            break;
        }
        offset += blen;
    }
    Ok(all)
}

fn rings_from_esri(geom: &Value, origin_mx: f64, origin_my: f64) -> Vec<Vec<[f32; 2]>> {
    let Some(rings) = geom.get("rings").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in rings {
        let Some(arr) = r.as_array() else { continue };
        let mut pts = Vec::with_capacity(arr.len());
        for pt in arr {
            if let (Some(lon), Some(lat)) = (pt.get(0).and_then(|v| v.as_f64()), pt.get(1).and_then(|v| v.as_f64())) {
                let (mx, my) = lonlat_to_mercator(lon, lat);
                pts.push([(mx - origin_mx) as f32, (my - origin_my) as f32]);
            }
        }
        if pts.len() > 3 && pts.first() == pts.last() {
            pts.pop();
        }
        if pts.len() >= 3 {
            out.push(pts);
        }
    }
    out
}

fn rings_from_geojson(geom: &Value, origin_mx: f64, origin_my: f64) -> Vec<Vec<[f32; 2]>> {
    let gtype = geom.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let Some(coords) = geom.get("coordinates").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut raw_rings = Vec::new();
    if gtype == "Polygon" {
        for r in coords { raw_rings.push(r); }
    } else if gtype == "MultiPolygon" {
        for poly in coords {
            if let Some(pa) = poly.as_array() {
                for r in pa { raw_rings.push(r); }
            }
        }
    }
    let mut out = Vec::new();
    for r in raw_rings {
        let Some(arr) = r.as_array() else { continue };
        let mut pts = Vec::with_capacity(arr.len());
        for pt in arr {
            if let (Some(lon), Some(lat)) = (pt.get(0).and_then(|v| v.as_f64()), pt.get(1).and_then(|v| v.as_f64())) {
                let (mx, my) = lonlat_to_mercator(lon, lat);
                pts.push([(mx - origin_mx) as f32, (my - origin_my) as f32]);
            }
        }
        if pts.len() > 3 && pts.first() == pts.last() {
            pts.pop();
        }
        if pts.len() >= 3 {
            out.push(pts);
        }
    }
    out
}

fn bbox_of_rings(rings: &[Vec<[f32; 2]>]) -> [f32; 4] {
    let mut b = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
    for r in rings {
        for p in r {
            b[0] = b[0].min(p[0]);
            b[1] = b[1].min(p[1]);
            b[2] = b[2].max(p[0]);
            b[3] = b[3].max(p[1]);
        }
    }
    b
}

#[inline]
fn point_in_rings(px: f32, py: f32, rings: &[Vec<[f32; 2]>]) -> bool {
    let mut inside = false;
    for r in rings {
        let n = r.len();
        let mut j = n - 1;
        for i in 0..n {
            let [xi, yi] = r[i];
            let [xj, yj] = r[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                inside = !inside;
            }
            j = i;
        }
    }
    inside
}

#[inline]
fn dist_point_to_rings(px: f32, py: f32, rings: &[Vec<[f32; 2]>]) -> f32 {
    let mut best_sq = f32::INFINITY;
    for r in rings {
        let n = r.len();
        for i in 0..n {
            let [ax, ay] = r[i];
            let [bx, by] = r[(i + 1) % n];
            let dx = bx - ax;
            let dy = by - ay;
            let l2 = dx * dx + dy * dy;
            let d2 = if l2 <= 1e-9 {
                (px - ax).powi(2) + (py - ay).powi(2)
            } else {
                let t = (((px - ax) * dx + (py - ay) * dy) / l2).clamp(0.0, 1.0);
                (px - (ax + t * dx)).powi(2) + (py - (ay + t * dy)).powi(2)
            };
            if d2 < best_sq {
                best_sq = d2;
            }
        }
    }
    best_sq.sqrt()
}

fn match_region_name(layer_name: &str, region_roman: &str) -> bool {
    let norm = normalize_name(layer_name);
    arcgis_region_tokens(region_roman)
        .iter()
        .any(|tok| norm.contains(&normalize_name(tok)))
}

struct PolyItem {
    bbox: [f32; 4],
    rings: Vec<Vec<[f32; 2]>>,
    name: String,
    com_code: u32,
    kind: u32,
    extra: u32,
}

struct PolyGrid {
    cell_m: f32,
    map: HashMap<(i32, i32), Vec<usize>>,
    oversized: Vec<usize>,
}

impl PolyGrid {
    fn build(items: &[PolyItem], cell_m: f32) -> Self {
        let mut map: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        let mut oversized = Vec::new();
        for (i, it) in items.iter().enumerate() {
            let x0 = (it.bbox[0] / cell_m).floor() as i32;
            let x1 = (it.bbox[2] / cell_m).floor() as i32;
            let y0 = (it.bbox[1] / cell_m).floor() as i32;
            let y1 = (it.bbox[3] / cell_m).floor() as i32;
            if ((x1 - x0 + 1) as i64) * ((y1 - y0 + 1) as i64) > 2500 {
                oversized.push(i);
                continue;
            }
            for gx in x0..=x1 {
                for gy in y0..=y1 {
                    map.entry((gx, gy)).or_default().push(i);
                }
            }
        }
        Self { cell_m, map, oversized }
    }
}

#[derive(Default)]
struct Arena {
    buf: Vec<u8>,
    map: HashMap<String, (u32, u32)>,
}

impl Arena {
    fn add(&mut self, s: &str) -> (u32, u32) {
        if s.is_empty() { return (0, 0); }
        if let Some(&hit) = self.map.get(s) { return hit; }
        let off = self.buf.len() as u32;
        let len = s.len() as u32;
        self.buf.extend_from_slice(s.as_bytes());
        self.map.insert(s.to_owned(), (off, len));
        (off, len)
    }
}

struct RemateRaw {
    pids: Vec<u32>,
    tasacion: u64,
    fecha: String,
    expediente: String,
    tribunal: String,
    url_pdf: String,
    deudor: String,
    ubicacion: String,
}

fn parse_remates_csv(
    entorno_dir: &Path,
    com_name_to_code: &HashMap<String, u32>,
    role_to_idxs: &HashMap<(u32, u32, u32), Vec<u32>>,
) -> Vec<RemateRaw> {
    let csv_p = entorno_dir.join("remates_tgr.csv");
    let tsv_p = entorno_dir.join("remates_tgr.tsv");
    let src = if csv_p.exists() { csv_p } else if tsv_p.exists() { tsv_p } else { return Vec::new(); };
    let Ok(raw) = fs::read_to_string(&src) else { return Vec::new(); };
    let text = raw.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let Some(hdr_line) = lines.next() else { return Vec::new(); };
    let delim = if hdr_line.contains('\t') {
        '\t'
    } else if hdr_line.matches(';').count() > hdr_line.matches(',').count() {
        ';'
    } else {
        ','
    };
    let headers: Vec<String> = hdr_line
        .split(delim)
        .map(|h| normalize_name(h).to_ascii_lowercase())
        .collect();
    let find_col = |keys: &[&str]| -> Option<usize> {
        headers.iter().position(|h| keys.iter().any(|k| h == k))
    };
    let i_com = find_col(&["comuna", "nombrecomuna", "nombre comuna"]);
    let i_deu = find_col(&["nombre de deudor", "nombre deudor", "deudor"]);
    let i_ubi = find_col(&["ubicacion inmueble", "ubicacion", "direccion"]);
    let i_exp = find_col(&["exp administrativo", "expediente"]);
    let i_rol = find_col(&["rol avaluo", "rolavaluo", "rol"]);
    let i_tas = find_col(&["tasacion", "monto tasacion"]);
    let i_fec = find_col(&["fecha remate", "fecharemate"]);
    let i_tri = find_col(&["tribunal", "juzgado"]);
    let i_pdf = find_col(&["url pdf", "urlpdf"]);

    let Some(ir) = i_rol else { return Vec::new(); };
    let mut out = Vec::new();
    for line in lines {
        if line.trim().is_empty() { continue; }
        let cols: Vec<&str> = line.split(delim).collect();
        let get = |oi: Option<usize>| -> String {
            oi.and_then(|i| cols.get(i)).map(|s| s.trim().trim_matches('"').to_owned()).unwrap_or_default()
        };
        let rol_raw = get(Some(ir));
        let com_raw = normalize_name(&get(i_com));
        let mut com_code = com_name_to_code.get(&com_raw).copied().unwrap_or(0);
        let parts: Vec<&str> = rol_raw.split('-').map(|s| s.trim()).collect();
        let (man, pred) = if parts.len() == 3 {
            if let Ok(c) = parts[0].parse::<u32>() {
                com_code = c;
            } else if let Some(&c) = com_name_to_code.get(&normalize_name(parts[0])) {
                com_code = c;
            }
            (parts[1].parse::<u32>().unwrap_or(0), parts[2].parse::<u32>().unwrap_or(0))
        } else if parts.len() == 2 {
            (parts[0].parse::<u32>().unwrap_or(0), parts[1].parse::<u32>().unwrap_or(0))
        } else {
            continue;
        };
        let Some(pids) = role_to_idxs.get(&(com_code, man, pred)) else { continue };
        let tas = get(i_tas).chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().unwrap_or(0);
        out.push(RemateRaw {
            pids: pids.clone(),
            tasacion: tas,
            fecha: get(i_fec),
            expediente: get(i_exp),
            tribunal: get(i_tri),
            url_pdf: get(i_pdf),
            deudor: get(i_deu),
            ubicacion: get(i_ubi),
        });
    }
    out
}

/// Construye `entorno_v2.bin` (`ENV2BIN1` v3) para **cualquier región de Chile**.
pub fn build_entorno_national(
    roles_bin: &Path,
    entorno_dir: &Path,
    output_bin: &Path,
    use_minvu: bool,
    use_ciren: bool,
    use_conaf: bool,
    tx: &Sender<EtlProgress>,
) -> Result<(), String> {
    fs::create_dir_all(entorno_dir).map_err(|e| format!("{e}"))?;
    let ds = Dataset::load(roles_bin)?;
    let n_props = ds.props.len();
    let origin_mx = ds.origin_mx;
    let origin_my = ds.origin_my;

    let mut com_name_to_code: HashMap<String, u32> = HashMap::new();
    let mut com_norm_set: HashSet<String> = HashSet::new();
    let mut active_regions: BTreeSet<String> = BTreeSet::new();
    for c in &ds.comunas {
        let nk = normalize_name(&c.name);
        com_name_to_code.insert(nk.clone(), c.code);
        com_norm_set.insert(nk);
        active_regions.insert(region_for_comuna(c.code, &c.name).roman.to_owned());
    }

    let mut role_to_idxs: HashMap<(u32, u32, u32), Vec<u32>> = HashMap::new();
    for (i, p) in ds.props.iter().enumerate() {
        let cc = ds.comunas[p.comuna_idx as usize].code;
        role_to_idxs.entry((cc, p.manzana, p.predio)).or_default().push(i as u32);
    }

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(45))
        .user_agent("VisorRolesV3/3.0 (Chile)")
        .build();

    let mut urban_items = Vec::<PolyItem>::new();
    let mut risk_items = Vec::<PolyItem>::new();
    let mut wetland_items = Vec::<PolyItem>::new();
    let mut prc_items = Vec::<PolyItem>::new();
    let mut prc_zones_table: Vec<(String, String, String, String)> = Vec::new();
    let mut prc_zone_map: HashMap<(String, String, String), u32> = HashMap::new();
    let mut conaf_items = Vec::<PolyItem>::new();
    let mut conaf_uso_names: Vec<String> = Vec::new();
    let mut conaf_uso_map: HashMap<String, usize> = HashMap::new();
    let mut role_species: HashMap<u32, BTreeSet<String>> = HashMap::new();
    let mut species_counter: HashMap<String, usize> = HashMap::new();

    // 1. MINVU Nacional (Limites Urbanos + PRC por región)
    if use_minvu {
        let _ = tx.send(EtlProgress::Stage { label: "Entorno: MINVU Límites Urbanos (nacional)...".into(), frac: 0.1 });
        let all_lu = query_arcgis_all(&agent, MINVU_LU_NACIONAL, "1=1", "COM,NOM", true, 1500, Some("0.00004"))
            .unwrap_or_default();
        for f in all_lu {
            let at = &f["attributes"];
            let com_n = normalize_name(at["COM"].as_str().unwrap_or(""));
            if !com_norm_set.contains(&com_n) { continue; }
            let rings = rings_from_esri(&f["geometry"], origin_mx, origin_my);
            if rings.is_empty() { continue; }
            let bb = bbox_of_rings(&rings);
            let nm = at["NOM"].as_str().or_else(|| at["COM"].as_str()).unwrap_or("Límite Urbano").to_owned();
            let cc = com_name_to_code.get(&com_n).copied().unwrap_or(0);
            urban_items.push(PolyItem { bbox: bb, rings, name: nm, com_code: cc, kind: 0, extra: 0 });
        }

        if let Ok(ipt_cat) = http_json(&agent, &format!("{MINVU_IPT_ROOT}?f=json")) {
            let services = ipt_cat["services"].as_array().cloned().unwrap_or_default();
            for svc in services {
                let sname = svc["name"].as_str().unwrap_or("");
                let stype = svc["type"].as_str().unwrap_or("");
                if stype != "FeatureServer" || !sname.starts_with("IPT/PRC_") { continue; }
                if !active_regions.iter().any(|r| match_region_name(sname, r)) { continue; }
                let svc_url = format!("{MINVU_IPT_ROOT}/{}/FeatureServer", sname.trim_start_matches("IPT/"));
                let Ok(meta) = http_json(&agent, &format!("{svc_url}?f=json")) else { continue };
                let layers = meta["layers"].as_array().cloned().unwrap_or_default();
                for ly in layers {
                    if ly["geometryType"].as_str() != Some("esriGeometryPolygon") { continue; }
                    let lid = ly["id"].as_i64().unwrap_or(-1);
                    let lname = ly["name"].as_str().unwrap_or("");
                    let ln_norm = normalize_name(lname);
                    let matched_com = com_norm_set.iter().find(|c| ln_norm.contains(c.as_str())).cloned();
                    let Some(mc) = matched_com else { continue };
                    if ln_norm.contains("ZNE") { continue; }
                    let is_risk = ln_norm.contains("RIESGO");
                    let feats = query_arcgis_all(&agent, &format!("{svc_url}/{lid}"), "1=1", "*", true, 1500, Some("0.00005"))
                        .unwrap_or_default();
                    for f in feats {
                        let rings = rings_from_esri(&f["geometry"], origin_mx, origin_my);
                        if rings.is_empty() { continue; }
                        let bb = bbox_of_rings(&rings);
                        let at = &f["attributes"];
                        let cc = com_name_to_code.get(&mc).copied().unwrap_or(0);
                        let zona = at["ZONA"].as_str().unwrap_or("").trim().to_owned();
                        let nom = at["NOM"].as_str().unwrap_or("").trim().to_owned();
                        if is_risk {
                            let label = if !nom.is_empty() { nom } else if !zona.is_empty() { zona } else { "Área de Riesgo PRC".into() };
                            risk_items.push(PolyItem { bbox: bb, rings, name: label, com_code: cc, kind: 3, extra: 0 });
                        } else {
                            let uperm: String = at["UPERM"].as_str().unwrap_or("").trim().chars().take(180).collect();
                            let zk = (mc.clone(), zona.clone(), nom.clone());
                            let zi = *prc_zone_map.entry(zk).or_insert_with(|| {
                                let id = prc_zones_table.len() as u32;
                                prc_zones_table.push((mc.clone(), zona.clone(), nom.clone(), uperm));
                                id
                            });
                            prc_items.push(PolyItem { bbox: bb, rings, name: zona, com_code: cc, kind: 0, extra: zi });
                        }
                    }
                }
            }
        }
        let _ = tx.send(EtlProgress::Log(format!("  MINVU: {} límites urbanos, {} zonas PRC, {} áreas de riesgo.", urban_items.len(), prc_zones_table.len(), risk_items.len())));
    }

    // 2. CIREN Catastro Frutícola (subcapas regionales de PRODUCTORES FRUTÍCOLAS, parent=54)
    if use_ciren {
        let _ = tx.send(EtlProgress::Stage { label: "Entorno: CIREN Catastro Frutícola nacional...".into(), frac: 0.35 });
        if let Ok(meta) = http_json(&agent, &format!("{CIREN_FRUT_ROOT}?f=json")) {
            let layers = meta["layers"].as_array().cloned().unwrap_or_default();
            for ly in layers {
                if ly["parentLayerId"].as_i64() != Some(54) { continue; }
                let lid = ly["id"].as_i64().unwrap_or(-1);
                let lname = ly["name"].as_str().unwrap_or("");
                if !active_regions.iter().any(|r| match_region_name(lname, r)) { continue; }
                let feats = query_arcgis_all(&agent, &format!("{CIREN_FRUT_ROOT}/{lid}"), "1=1", "*", false, 2000, None)
                    .unwrap_or_default();
                for f in feats {
                    let at = &f["attributes"];
                    let com_str = at["desccomu"].as_str().or_else(|| at["COMUNA"].as_str()).or_else(|| at["comuna"].as_str()).unwrap_or("");
                    let Some(&cc) = com_name_to_code.get(&normalize_name(com_str)) else { continue };
                    let rol_s = at["rolpredi"].as_str().or_else(|| at["ROL"].as_str()).or_else(|| at["rol"].as_str()).unwrap_or("");
                    let parts: Vec<&str> = rol_s.trim().split(|c: char| c == '-' || c == ' ').filter(|s| !s.is_empty()).collect();
                    if parts.len() < 2 { continue; }
                    let (Ok(m), Ok(p)) = (parts[parts.len() - 2].parse::<u32>(), parts[parts.len() - 1].parse::<u32>()) else { continue };
                    let Some(pids) = role_to_idxs.get(&(cc, m, p)) else { continue };
                    for col in ["especie_01", "especie_02", "especie_03", "especie_04", "ESPECIE_01", "ESPECIE_02"] {
                        let sp = normalize_name(at[col].as_str().unwrap_or(""));
                        if !sp.is_empty() && sp != "SIN DATO" && sp != "NULL" && sp != "NONE" {
                            *species_counter.entry(sp.clone()).or_insert(0) += 1;
                            for &pid in pids {
                                role_species.entry(pid).or_default().insert(sp.clone());
                            }
                        }
                    }
                }
            }
        }
        let _ = tx.send(EtlProgress::Log(format!("  CIREN: {} predios frutícolas cruzados por ROL.", role_species.len())));
    }

    // 3. CONAF Uso de la Tierra + MMA Humedales Urbanos
    if use_conaf {
        let _ = tx.send(EtlProgress::Stage { label: "Entorno: CONAF Uso de la Tierra y MMA Humedales...".into(), frac: 0.6 });
        if let Ok(meta) = http_json(&agent, &format!("{CONAF_USO_ROOT}?f=json")) {
            let layers = meta["layers"].as_array().cloned().unwrap_or_default();
            for ly in layers {
                if ly["parentLayerId"].as_i64() != Some(0) { continue; }
                let lid = ly["id"].as_i64().unwrap_or(-1);
                let lname = ly["name"].as_str().unwrap_or("");
                if !active_regions.iter().any(|r| match_region_name(lname, r)) { continue; }
                // Descubrir nombre del campo de comuna y uso dinámicamente
                let linfo = http_json(&agent, &format!("{CONAF_USO_ROOT}/{lid}?f=json")).unwrap_or(Value::Null);
                let fnames: Vec<String> = linfo["fields"].as_array()
                    .map(|a| a.iter().filter_map(|f| f["name"].as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                let com_field = fnames.iter().find(|n| n.eq_ignore_ascii_case("nom_com") || n.eq_ignore_ascii_case("comuna")).cloned();
                let uso_field = fnames.iter().find(|n| n.to_ascii_lowercase().starts_with("uso_2") || n.to_ascii_lowercase().starts_with("uso_1")).cloned();
                let desc_field = fnames.iter().find(|n| n.to_ascii_lowercase().starts_with("des_uso_")).cloned();
                let (Some(cf), Some(uf)) = (com_field, uso_field) else { continue };
                let out_f = if let Some(ref df) = desc_field { format!("{cf},{uf},{df}") } else { format!("{cf},{uf}") };
                let feats = query_arcgis_all(&agent, &format!("{CONAF_USO_ROOT}/{lid}"), "1=1", &out_f, true, 1500, Some("0.00025"))
                    .unwrap_or_default();
                for f in feats {
                    let at = &f["attributes"];
                    let cn = normalize_name(at[&cf].as_str().unwrap_or(""));
                    let Some(&cc) = com_name_to_code.get(&cn) else { continue };
                    let code = at[&uf].as_str().unwrap_or("").trim().to_owned();
                    let desc = desc_field.as_ref().and_then(|df| at[df].as_str()).unwrap_or("").trim().to_owned();
                    let rings = rings_from_esri(&f["geometry"], origin_mx, origin_my);
                    if rings.is_empty() { continue; }
                    let bb = bbox_of_rings(&rings);
                    if code.starts_with("05") {
                        let nm = desc.split(',').nth(1).unwrap_or("Humedal CONAF").trim().to_owned();
                        wetland_items.push(PolyItem { bbox: bb, rings, name: nm, com_code: cc, kind: 1, extra: 0 });
                    } else if code.starts_with("04") || code.starts_with("02") {
                        let (short, bit) = if code.starts_with("0402") || code.starts_with("0403") {
                            ("Bosque Nativo".to_owned(), ENV_HAS_BOSQUE_NATIVO)
                        } else if code.starts_with("0401") {
                            ("Plantación Forestal".to_owned(), ENV_HAS_PLANTACION)
                        } else {
                            ("Terreno Agrícola".to_owned(), ENV_HAS_USO_AGRICOLA)
                        };
                        let ui = *conaf_uso_map.entry(short.clone()).or_insert_with(|| {
                            let id = conaf_uso_names.len();
                            if id < 254 { conaf_uso_names.push(short); }
                            id.min(253)
                        });
                        conaf_items.push(PolyItem { bbox: bb, rings, name: String::new(), com_code: cc, kind: bit as u32, extra: ui as u32 });
                    }
                }
            }
        }
        // MMA Humedales Urbanos nacional
        if let Ok(resp) = agent.get(MMA_HUM_ZIP).call() {
            let mut zbytes = Vec::new();
            if resp.into_reader().read_to_end(&mut zbytes).is_ok() {
                if let Ok(mut z) = ZipArchive::new(std::io::Cursor::new(zbytes)) {
                    for i in 0..z.len() {
                        let Ok(mut zf) = z.by_index(i) else { continue };
                        if !zf.name().to_ascii_lowercase().ends_with(".geojson") { continue; }
                        let mut s = String::new();
                        if zf.read_to_string(&mut s).is_err() { continue; }
                        if let Ok(gj) = serde_json::from_str::<Value>(&s) {
                            for f in gj["features"].as_array().cloned().unwrap_or_default() {
                                let cn = normalize_name(f["properties"]["comuna"].as_str().unwrap_or(""));
                                if !com_norm_set.contains(&cn) { continue; }
                                let rings = rings_from_geojson(&f["geometry"], origin_mx, origin_my);
                                if rings.is_empty() { continue; }
                                let bb = bbox_of_rings(&rings);
                                let nm = f["properties"]["nombre_humedal"].as_str().unwrap_or("Humedal Urbano").to_owned();
                                let cc = com_name_to_code.get(&cn).copied().unwrap_or(0);
                                wetland_items.push(PolyItem { bbox: bb, rings, name: nm, com_code: cc, kind: 2, extra: 0 });
                            }
                        }
                    }
                }
            }
        }
        let _ = tx.send(EtlProgress::Log(format!("  CONAF/MMA: {} humedales, {} polígonos bosque/agrícola.", wetland_items.len(), conaf_items.len())));
    }

    // 4. Remates TGR locales si existe CSV/TSV
    let remates = parse_remates_csv(entorno_dir, &com_name_to_code, &role_to_idxs);
    let _ = tx.send(EtlProgress::Stage { label: "Cruzando espacialmente predios (paralelo)...".into(), frac: 0.85 });

    // Cruce espacial rápido en Rust con grillas + fallback oversized
    let urban_grid = PolyGrid::build(&urban_items, 1000.0);
    let wet_grid = PolyGrid::build(&wetland_items, 1000.0);
    let risk_grid = PolyGrid::build(&risk_items, 500.0);
    let prc_grid = PolyGrid::build(&prc_items, 500.0);
    let conaf_grid = PolyGrid::build(&conaf_items, 1000.0);

    let mut dist_urbano = vec![-1.0_f32; n_props];
    let mut prc_zone_idx = vec![u32::MAX; n_props];
    let mut frut_mask = vec![0u32; n_props];
    let mut flags = vec![0u16; n_props];
    let mut dist_humedal = vec![u16::MAX; n_props];
    let mut remate_idx_arr = vec![u16::MAX; n_props];
    let mut conaf_uso_idx = vec![255u8; n_props];

    for i in 0..n_props {
        let b = ds.bboxes[i];
        let cx = 0.5 * (b[0] + b[2]);
        let cy = 0.5 * (b[1] + b[3]);
        let gx = (cx / urban_grid.cell_m).floor() as i32;
        let gy = (cy / urban_grid.cell_m).floor() as i32;

        // Radio Urbano
        let mut inside_u = false;
        let u_iter = urban_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(urban_grid.oversized.iter());
        for &ui in u_iter {
            let it = &urban_items[ui];
            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                inside_u = true;
                break;
            }
        }
        if inside_u {
            dist_urbano[i] = 0.0;
            flags[i] |= ENV_IN_URBANO;
        } else if !urban_items.is_empty() {
            let mut best_d = f32::INFINITY;
            for it in &urban_items {
                let dx = if cx >= it.bbox[0] && cx <= it.bbox[2] { 0.0 } else { (cx - it.bbox[0]).abs().min((cx - it.bbox[2]).abs()) };
                let dy = if cy >= it.bbox[1] && cy <= it.bbox[3] { 0.0 } else { (cy - it.bbox[1]).abs().min((cy - it.bbox[3]).abs()) };
                if dx * dx + dy * dy < best_d * best_d {
                    let d = dist_point_to_rings(cx, cy, &it.rings);
                    if d < best_d { best_d = d; }
                }
            }
            if best_d.is_finite() { dist_urbano[i] = best_d; }
        }

        // Humedales
        let mut inside_h = false;
        let w_iter = wet_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(wet_grid.oversized.iter());
        for &wi in w_iter {
            let it = &wetland_items[wi];
            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                inside_h = true;
                break;
            }
        }
        if inside_h {
            dist_humedal[i] = 0;
            flags[i] |= ENV_IN_HUMEDAL | ENV_NEAR_HUMEDAL_200;
        } else if !wetland_items.is_empty() {
            let mut best_lb = f32::INFINITY;
            let mut best_w = None;
            for (wi, it) in wetland_items.iter().enumerate() {
                let dx = if cx >= it.bbox[0] && cx <= it.bbox[2] { 0.0 } else { (cx - it.bbox[0]).abs().min((cx - it.bbox[2]).abs()) };
                let dy = if cy >= it.bbox[1] && cy <= it.bbox[3] { 0.0 } else { (cy - it.bbox[1]).abs().min((cy - it.bbox[3]).abs()) };
                let lb = dx * dx + dy * dy;
                if lb < best_lb { best_lb = lb; best_w = Some(wi); }
            }
            if let Some(wi) = best_w {
                let dm = if best_lb <= 25_000_000.0 {
                    dist_point_to_rings(cx, cy, &wetland_items[wi].rings).round().min(65535.0) as u16
                } else {
                    best_lb.sqrt().round().min(65535.0) as u16
                };
                dist_humedal[i] = dm;
                if dm <= 200 { flags[i] |= ENV_NEAR_HUMEDAL_200; }
            }
        }

        // PRC & Riesgo
        let pgx = (cx / prc_grid.cell_m).floor() as i32;
        let pgy = (cy / prc_grid.cell_m).floor() as i32;
        for &pi in prc_grid.map.get(&(pgx, pgy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(prc_grid.oversized.iter()) {
            let it = &prc_items[pi];
            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                prc_zone_idx[i] = it.extra;
                break;
            }
        }
        for &ri in risk_grid.map.get(&(pgx, pgy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(risk_grid.oversized.iter()) {
            let it = &risk_items[ri];
            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                flags[i] |= ENV_IN_PRC_RIESGO;
                break;
            }
        }

        // CONAF Uso
        for &ci in conaf_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(conaf_grid.oversized.iter()) {
            let it = &conaf_items[ci];
            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                conaf_uso_idx[i] = it.extra as u8;
                flags[i] |= it.kind as u16;
                break;
            }
        }
    }

    // Frutales top 31 especies
    let mut sp_vec: Vec<(String, usize)> = species_counter.into_iter().collect();
    sp_vec.sort_by(|a, b| b.1.cmp(&a.1));
    let top_species: Vec<String> = sp_vec.into_iter().take(31).map(|(s, _)| s).collect();
    let sp_to_bit: HashMap<&str, u32> = top_species.iter().enumerate().map(|(i, s)| (s.as_str(), 1u32 << i)).collect();
    for (&pid, sps) in &role_species {
        let mut mask = 0u32;
        for sp in sps {
            mask |= sp_to_bit.get(sp.as_str()).copied().unwrap_or(1u32 << 31);
        }
        frut_mask[pid as usize] = mask;
        flags[pid as usize] |= ENV_HAS_FRUTAL;
    }

    for (ri, rm) in remates.iter().enumerate() {
        if ri >= 65535 { break; }
        for &pid in &rm.pids {
            flags[pid as usize] |= ENV_EN_REMATE_TGR;
            remate_idx_arr[pid as usize] = ri as u16;
        }
    }

    // Empaquetar ENV2BIN1 v3
    let mut arena = Arena::default();
    let mut props_buf = Vec::with_capacity(n_props * 20);
    for i in 0..n_props {
        props_buf.extend_from_slice(&dist_urbano[i].to_le_bytes());
        props_buf.extend_from_slice(&prc_zone_idx[i].to_le_bytes());
        props_buf.extend_from_slice(&frut_mask[i].to_le_bytes());
        props_buf.extend_from_slice(&flags[i].to_le_bytes());
        props_buf.extend_from_slice(&dist_humedal[i].to_le_bytes());
        props_buf.extend_from_slice(&remate_idx_arr[i].to_le_bytes());
        props_buf.push(conaf_uso_idx[i]);
        props_buf.push(0);
    }

    let mut frut_sp_buf = Vec::with_capacity(top_species.len() * 8);
    for sp in &top_species {
        let (o, l) = arena.add(sp);
        frut_sp_buf.extend_from_slice(&o.to_le_bytes());
        frut_sp_buf.extend_from_slice(&l.to_le_bytes());
    }
    let mut conaf_usos_buf = Vec::with_capacity(conaf_uso_names.len() * 8);
    for u in &conaf_uso_names {
        let (o, l) = arena.add(u);
        conaf_usos_buf.extend_from_slice(&o.to_le_bytes());
        conaf_usos_buf.extend_from_slice(&l.to_le_bytes());
    }
    let mut prc_zones_buf = Vec::with_capacity(prc_zones_table.len() * 32);
    for (c, z, n, up) in &prc_zones_table {
        for s in [c, z, n, up] {
            let (o, l) = arena.add(s);
            prc_zones_buf.extend_from_slice(&o.to_le_bytes());
            prc_zones_buf.extend_from_slice(&l.to_le_bytes());
        }
    }
    let mut remates_buf = Vec::with_capacity(remates.len() * 60);
    for rm in &remates {
        remates_buf.extend_from_slice(&rm.pids[0].to_le_bytes());
        remates_buf.extend_from_slice(&rm.tasacion.to_le_bytes());
        for s in [&rm.fecha, &rm.expediente, &rm.tribunal, &rm.url_pdf, &rm.deudor, &rm.ubicacion] {
            let (o, l) = arena.add(s);
            remates_buf.extend_from_slice(&o.to_le_bytes());
            remates_buf.extend_from_slice(&l.to_le_bytes());
        }
    }
    let mut frut_pids: Vec<u32> = role_species.keys().copied().collect();
    frut_pids.sort();
    let mut frut_texts_buf = Vec::with_capacity(frut_pids.len() * 12);
    for pid in frut_pids {
        let txt = role_species[&pid].iter().cloned().collect::<Vec<_>>().join(", ");
        let (o, l) = arena.add(&txt);
        frut_texts_buf.extend_from_slice(&pid.to_le_bytes());
        frut_texts_buf.extend_from_slice(&o.to_le_bytes());
        frut_texts_buf.extend_from_slice(&l.to_le_bytes());
    }

    let mut rings_buf = Vec::<u8>::new();
    let mut verts_buf = Vec::<u8>::new();
    let mut num_rings = 0u32;
    let mut num_verts = 0u32;
    let mut pack_ov = |items: &[PolyItem]| -> Vec<u8> {
        let mut buf = Vec::with_capacity(items.len() * 24);
        for it in items {
            let rs = num_rings;
            for r in &it.rings {
                let vs = num_verts;
                for v in r {
                    verts_buf.extend_from_slice(&v[0].to_le_bytes());
                    verts_buf.extend_from_slice(&v[1].to_le_bytes());
                }
                rings_buf.extend_from_slice(&vs.to_le_bytes());
                rings_buf.extend_from_slice(&(r.len() as u32).to_le_bytes());
                num_verts += r.len() as u32;
                num_rings += 1;
            }
            let (no, nl) = arena.add(&it.name);
            buf.extend_from_slice(&rs.to_le_bytes());
            buf.extend_from_slice(&(it.rings.len() as u32).to_le_bytes());
            buf.extend_from_slice(&no.to_le_bytes());
            buf.extend_from_slice(&nl.to_le_bytes());
            buf.extend_from_slice(&it.com_code.to_le_bytes());
            buf.extend_from_slice(&it.kind.to_le_bytes());
        }
        buf
    };
    let urban_buf = pack_ov(&urban_items);
    let wet_buf = pack_ov(&wetland_items);
    let risk_buf = pack_ov(&risk_items);

    let mut off = 176u64;
    let props_off = off; off += props_buf.len() as u64;
    let frut_sp_off = off; off += frut_sp_buf.len() as u64;
    let conaf_usos_off = off; off += conaf_usos_buf.len() as u64;
    let prc_zones_off = off; off += prc_zones_buf.len() as u64;
    let remates_off = off; off += remates_buf.len() as u64;
    let frut_texts_off = off; off += frut_texts_buf.len() as u64;
    let urban_off = off; off += urban_buf.len() as u64;
    let wet_off = off; off += wet_buf.len() as u64;
    let risk_off = off; off += risk_buf.len() as u64;
    let rings_off = off; off += rings_buf.len() as u64;
    let verts_off = off; off += verts_buf.len() as u64;
    let strings_off = off;

    let tmp = output_bin.with_extension("bin.tmp");
    {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp).map_err(|e| format!("{e}"))?);
        w.write_all(b"ENV2BIN1").map_err(|e| format!("{e}"))?;
        for u in [
            3u32, n_props as u32, top_species.len() as u32, conaf_uso_names.len() as u32,
            prc_zones_table.len() as u32, remates.len() as u32, role_species.len() as u32,
            urban_items.len() as u32, wetland_items.len() as u32, risk_items.len() as u32,
            num_rings, num_verts, arena.buf.len() as u32,
        ] {
            w.write_all(&u.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        w.write_all(&[0u8; 4]).map_err(|e| format!("{e}"))?;
        for q in [
            props_off, frut_sp_off, conaf_usos_off, prc_zones_off, remates_off,
            frut_texts_off, urban_off, wet_off, risk_off, rings_off, verts_off, strings_off,
        ] {
            w.write_all(&q.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        w.write_all(&origin_mx.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&origin_my.to_le_bytes()).map_err(|e| format!("{e}"))?;
        for s in [
            &props_buf, &frut_sp_buf, &conaf_usos_buf, &prc_zones_buf, &remates_buf,
            &frut_texts_buf, &urban_buf, &wet_buf, &risk_buf, &rings_buf, &verts_buf, &arena.buf,
        ] {
            w.write_all(s).map_err(|e| format!("{e}"))?;
        }
        w.flush().map_err(|e| format!("{e}"))?;
    }
    if output_bin.exists() { let _ = fs::remove_file(output_bin); }
    fs::rename(&tmp, output_bin).map_err(|e| format!("{e}"))?;
    let _ = tx.send(EtlProgress::Log(format!("entorno_v2.bin nacional listo ({} remates TGR).", remates.len())));
    Ok(())
}

