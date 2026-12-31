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
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::Duration;
use zip::ZipArchive;

const HTTP_CACHE_TTL_SECS: u64 = 30 * 86_400; // 30 días de caché local para capas públicas

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EntornoManifest {
    sig: String,
    size: u64,
}

fn hash_str(s: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn file_sig_s(path: &Path) -> String {
    let meta = fs::metadata(path).ok();
    let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mt = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{sz}:{mt}")
}

fn is_fresh_file(path: &Path, ttl_secs: u64) -> bool {
    fs::metadata(path)
        .ok()
        .filter(|m| m.len() > 0)
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map_or(false, |d| d.as_secs() < ttl_secs)
}

/// Extrae el año más reciente mencionado en el nombre de una capa CIREN, ej:
/// `"REGIÓN DE VALPARAÍSO // PRODUCTORES FRUTÍCOLAS (CIREN 2025)"` -> `Some(2025)`.
fn extract_ciren_year(layer_name: &str) -> Option<u16> {
    let mut best: Option<u16> = None;
    let bytes = layer_name.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let after_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit();
            if before_ok && after_ok {
                if let Ok(y) = std::str::from_utf8(&bytes[i..i + 4]).unwrap_or("").parse::<u16>() {
                    if (1995..=2040).contains(&y) {
                        best = Some(best.map_or(y, |b| b.max(y)));
                    }
                }
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    best
}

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

fn http_json(agent: &ureq::Agent, url: &str, cache_dir: &Path, force: bool) -> Result<Value, String> {
    let cache_p = cache_dir.join(format!("{}.json", hash_str(url)));
    if !force && is_fresh_file(&cache_p, HTTP_CACHE_TTL_SECS) {
        if let Ok(raw) = fs::read_to_string(&cache_p) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return Ok(v);
            }
        }
    }
    let mut last_err = String::new();
    for attempt in 0..3 {
        let res = agent
            .get(url)
            .call()
            .map_err(|e| format!("{e}"))
            .and_then(|r| {
                let mut s = String::new();
                r.into_reader().read_to_string(&mut s).map_err(|e| format!("{e}"))?;
                let v = serde_json::from_str::<Value>(&s).map_err(|e| format!("JSON inválido: {e}"))?;
                if v.get("error").is_none() {
                    let _ = fs::create_dir_all(cache_dir);
                    let _ = fs::write(&cache_p, &s);
                }
                Ok(v)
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
    // Fallback offline: si falló la red, usar caché expirada si existe
    if let Ok(raw) = fs::read_to_string(&cache_p) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            return Ok(v);
        }
    }
    Err(last_err)
}

#[derive(Clone, Copy)]
struct ArcgisQueryOpts<'a> {
    where_clause: &'a str,
    out_fields: &'a str,
    return_geom: bool,
    page_size: usize,
    max_offset: Option<&'a str>,
    geom_precision: Option<u8>,
    envelope_wgs84: Option<[f64; 4]>, // [lon_min, lat_min, lon_max, lat_max]
}

fn bbox_mercator_to_wgs84_envelope(bb_abs: [f64; 4]) -> [f64; 4] {
    let (lon0, lat0) = crate::geo::mercator_to_lonlat(bb_abs[0], bb_abs[1]);
    let (lon1, lat1) = crate::geo::mercator_to_lonlat(bb_abs[2], bb_abs[3]);
    let min_lon = ((lon0.min(lon1) * 1000.0).floor() / 1000.0).clamp(-180.0, 180.0);
    let max_lon = ((lon0.max(lon1) * 1000.0).ceil() / 1000.0).clamp(-180.0, 180.0);
    let min_lat = ((lat0.min(lat1) * 1000.0).floor() / 1000.0).clamp(-90.0, 90.0);
    let max_lat = ((lat0.max(lat1) * 1000.0).ceil() / 1000.0).clamp(-90.0, 90.0);
    [min_lon, min_lat, max_lon, max_lat]
}

fn arcgis_filter_qs(opts: &ArcgisQueryOpts<'_>) -> String {
    let mut qs = format!("where={}", urlencode(opts.where_clause));
    if let Some([x0, y0, x1, y1]) = opts.envelope_wgs84 {
        qs.push_str(&format!(
            "&geometry={x0:.3},{y0:.3},{x1:.3},{y1:.3}&geometryType=esriGeometryEnvelope&inSR=4326&spatialRel=esriSpatialRelIntersects"
        ));
    }
    qs
}

fn arcgis_page_url(layer_url: &str, opts: &ArcgisQueryOpts<'_>, filter_qs: &str, offset: usize, page_size: usize) -> String {
    let mut url = format!(
        "{}/query?{filter_qs}&outFields={}&returnGeometry={}&outSR=4326&resultOffset={offset}&resultRecordCount={page_size}&f=json",
        layer_url.trim_end_matches('/'),
        urlencode(opts.out_fields),
        if opts.return_geom { "true" } else { "false" },
    );
    if opts.return_geom {
        if let Some(mo) = opts.max_offset {
            url.push_str("&maxAllowableOffset=");
            url.push_str(mo);
        }
        if let Some(gp) = opts.geom_precision {
            url.push_str(&format!("&geometryPrecision={gp}"));
        }
    }
    url
}

/// Descarga ArcGIS con pushdown espacial/WHERE, `returnCountOnly=true` y paginación paralela (hasta 6 hilos).
fn query_arcgis_parallel(
    agent: &ureq::Agent,
    layer_url: &str,
    opts: &ArcgisQueryOpts<'_>,
    cache_dir: &Path,
    force: bool,
    cancel: &AtomicBool,
) -> Result<Vec<Value>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    let page_size = opts.page_size.clamp(100, 2000);
    let filter_qs = arcgis_filter_qs(opts);
    let count_url = format!("{}/query?{filter_qs}&returnCountOnly=true&f=json", layer_url.trim_end_matches('/'));
    let total_opt: Option<usize> = http_json(agent, &count_url, cache_dir, force)
        .ok()
        .and_then(|v| {
            if v.get("error").is_some() { None } else { v["count"].as_u64().map(|c| c as usize) }
        });

    if let Some(total) = total_opt {
        if total == 0 {
            return Ok(Vec::new());
        }
        let offsets: Vec<usize> = (0..total).step_by(page_size).collect();
        if offsets.len() == 1 {
            let url = arcgis_page_url(layer_url, opts, &filter_qs, 0, page_size);
            let data = http_json(agent, &url, cache_dir, force)?;
            if data.get("error").is_some() {
                return Err(format!("ArcGIS error en {layer_url}: {}", data["error"]));
            }
            let batch = data.get("features").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let exceeded = data.get("exceededTransferLimit").and_then(|v| v.as_bool()).unwrap_or(false);
            if exceeded && batch.len() < page_size && !batch.is_empty() {
                let mut all = batch;
                let mut off = all.len();
                while off < total && !cancel.load(Ordering::Relaxed) {
                    let u2 = arcgis_page_url(layer_url, opts, &filter_qs, off, page_size);
                    let d2 = http_json(agent, &u2, cache_dir, force)?;
                    let b2 = d2.get("features").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    if b2.is_empty() { break; }
                    off += b2.len();
                    all.extend(b2);
                }
                return Ok(all);
            }
            return Ok(batch);
        }

        // Paginación paralela (hasta 6 hilos)
        let workers = 6.min(offsets.len()).max(1);
        let next_i = AtomicUsize::new(0);
        let slots: Mutex<Vec<Option<Vec<Value>>>> = {
            let mut v = Vec::with_capacity(offsets.len());
            for _ in 0..offsets.len() { v.push(None); }
            Mutex::new(v)
        };
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let short_exceeded = AtomicBool::new(false);

        std::thread::scope(|scope| {
            for _ in 0..workers {
                let next_i = &next_i;
                let offsets = &offsets;
                let slots = &slots;
                let first_err = &first_err;
                let short_exceeded = &short_exceeded;
                let filter_qs = &filter_qs;
                scope.spawn(move || loop {
                    if cancel.load(Ordering::Relaxed) || first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let pi = next_i.fetch_add(1, Ordering::Relaxed);
                    if pi >= offsets.len() { break; }
                    let off = offsets[pi];
                    let url = arcgis_page_url(layer_url, opts, filter_qs, off, page_size);
                    match http_json(agent, &url, cache_dir, force) {
                        Ok(data) if data.get("error").is_none() => {
                            let batch = data.get("features").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                            let exc = data.get("exceededTransferLimit").and_then(|v| v.as_bool()).unwrap_or(false);
                            if exc && batch.len() < page_size && off + batch.len() < total {
                                short_exceeded.store(true, Ordering::Relaxed);
                            }
                            if let Ok(mut g) = slots.lock() {
                                g[pi] = Some(batch);
                            }
                        }
                        Ok(data) => {
                            let mut g = first_err.lock().unwrap();
                            if g.is_none() {
                                *g = Some(format!("ArcGIS error en {layer_url}: {}", data["error"]));
                            }
                            break;
                        }
                        Err(e) => {
                            let mut g = first_err.lock().unwrap();
                            if g.is_none() { *g = Some(e); }
                            break;
                        }
                    }
                });
            }
        });
        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
        if !short_exceeded.load(Ordering::Relaxed) {
            let mut all = Vec::with_capacity(total);
            for opt in slots.into_inner().unwrap_or_default() {
                if let Some(b) = opt { all.extend(b); }
            }
            return Ok(all);
        }
    }

    // Fallback secuencial si el servidor no soporta returnCountOnly o redujo maxRecordCount
    let mut all = Vec::new();
    let mut offset = 0usize;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }
        let url = arcgis_page_url(layer_url, opts, &filter_qs, offset, page_size);
        let data = http_json(agent, &url, cache_dir, force)?;
        if data.get("error").is_some() {
            return Err(format!("ArcGIS error en {layer_url}: {}", data["error"]));
        }
        let batch = data.get("features").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let blen = batch.len();
        all.extend(batch);
        let exceeded = data.get("exceededTransferLimit").and_then(|v| v.as_bool()).unwrap_or(false);
        if blen == 0 || (!exceeded && blen < page_size) {
            break;
        }
        offset += blen;
    }
    Ok(all)
}

/// Elige los campos `uso_XX` y `des_uso_XX` con el año más reciente (ej. `uso_21`, `des_uso_21`).
fn pick_latest_conaf_fields(field_names: &[String]) -> (Option<String>, Option<String>, Option<String>) {
    let com_field = field_names
        .iter()
        .find(|n| n.eq_ignore_ascii_case("nom_com") || n.eq_ignore_ascii_case("comuna"))
        .cloned();
    let trailing_yr = |name: &str| -> u16 {
        let digits: String = name.rsplit('_').next().unwrap_or("").chars().filter(|c| c.is_ascii_digit()).collect();
        match digits.parse::<u16>() {
            Ok(v) if v < 100 => if v >= 80 { 1900 + v } else { 2000 + v },
            Ok(v) => v,
            Err(_) => 0,
        }
    };
    let uso_field = field_names
        .iter()
        .filter(|n| {
            let l = n.to_ascii_lowercase();
            l.starts_with("uso_2") || l.starts_with("uso_1") || l.starts_with("uso_0")
        })
        .max_by_key(|n| trailing_yr(n))
        .cloned();
    let desc_field = field_names
        .iter()
        .filter(|n| n.to_ascii_lowercase().starts_with("des_uso_"))
        .max_by_key(|n| trailing_yr(n))
        .cloned();
    (com_field, uso_field, desc_field)
}

/// Construye un `WHERE UPPER(com_field) IN (...)` incluyendo variantes con y sin tilde.
fn build_ciren_where_clause(com_field: &str, names: &[(String, String)]) -> String {
    let mut vals: BTreeSet<String> = BTreeSet::new();
    for (norm, upper_raw) in names {
        let n = norm.trim().replace('\'', "''");
        let u = upper_raw.trim().replace('\'', "''");
        if !n.is_empty() { vals.insert(format!("'{n}'")); }
        if !u.is_empty() { vals.insert(format!("'{u}'")); }
    }
    if vals.is_empty() {
        return "1=1".to_owned();
    }
    let joined = vals.into_iter().collect::<Vec<_>>().join(",");
    format!("UPPER({com_field}) IN ({joined})")
}

const MMA_BIN_MAGIC: &[u8; 8] = b"MMAWET01";

fn save_mma_bin(path: &Path, zip_size: u64, zip_mtime: u64, items: &[AbsPolyItem]) -> Result<(), String> {
    let tmp = path.with_extension("bin.tmp");
    let mut w = BufWriter::with_capacity(256 * 1024, File::create(&tmp).map_err(|e| format!("{e}"))?);
    w.write_all(MMA_BIN_MAGIC).map_err(|e| format!("{e}"))?;
    w.write_all(&1u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&zip_size.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&zip_mtime.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(items.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    for it in items {
        for b in it.bbox { w.write_all(&b.to_le_bytes()).map_err(|e| format!("{e}"))?; }
        let nb = it.name.as_bytes();
        w.write_all(&(nb.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(nb).map_err(|e| format!("{e}"))?;
        w.write_all(&it.kind.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(it.rings.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        for r in &it.rings {
            w.write_all(&(r.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
            for &[x, y] in r {
                w.write_all(&x.to_le_bytes()).map_err(|e| format!("{e}"))?;
                w.write_all(&y.to_le_bytes()).map_err(|e| format!("{e}"))?;
            }
        }
    }
    w.flush().map_err(|e| format!("{e}"))?;
    drop(w);
    if path.exists() { let _ = fs::remove_file(path); }
    fs::rename(&tmp, path).map_err(|e| format!("{e}"))?;
    Ok(())
}

fn load_mma_bin(
    path: &Path,
    expected_sz: u64,
    expected_mt: u64,
    filter_bb: [f64; 4],
    com_name_to_code: &HashMap<String, u32>,
) -> Option<Vec<AbsPolyItem>> {
    let b = fs::read(path).ok()?;
    if b.len() < 32 || &b[0..8] != MMA_BIN_MAGIC { return None; }
    let mut off = 8usize;
    let ru32 = |buf: &[u8], o: &mut usize| -> Option<u32> {
        let v = u32::from_le_bytes(buf.get(*o..*o + 4)?.try_into().ok()?);
        *o += 4;
        Some(v)
    };
    let ru64 = |buf: &[u8], o: &mut usize| -> Option<u64> {
        let v = u64::from_le_bytes(buf.get(*o..*o + 8)?.try_into().ok()?);
        *o += 8;
        Some(v)
    };
    let rf64 = |buf: &[u8], o: &mut usize| -> Option<f64> {
        let v = f64::from_le_bytes(buf.get(*o..*o + 8)?.try_into().ok()?);
        *o += 8;
        Some(v)
    };
    if ru32(&b, &mut off)? != 1 { return None; }
    if ru64(&b, &mut off)? != expected_sz { return None; }
    if ru64(&b, &mut off)? != expected_mt { return None; }
    let count = ru32(&b, &mut off)? as usize;
    let mut out = Vec::new();
    for _ in 0..count {
        let bb = [rf64(&b, &mut off)?, rf64(&b, &mut off)?, rf64(&b, &mut off)?, rf64(&b, &mut off)?];
        let nlen = ru32(&b, &mut off)? as usize;
        let name = std::str::from_utf8(b.get(off..off.checked_add(nlen)?)?).ok()?.to_owned();
        off += nlen;
        let kind = ru32(&b, &mut off)?;
        let nr = ru32(&b, &mut off)? as usize;
        let keep = bbox_overlaps(bb, filter_bb);
        let mut rings = if keep { Vec::with_capacity(nr) } else { Vec::new() };
        for _ in 0..nr {
            let np = ru32(&b, &mut off)? as usize;
            if keep {
                let mut pts = Vec::with_capacity(np);
                for _ in 0..np {
                    pts.push([rf64(&b, &mut off)?, rf64(&b, &mut off)?]);
                }
                rings.push(pts);
            } else {
                off = off.checked_add(np.checked_mul(16)?)?;
            }
        }
        if keep {
            // La comuna se guarda como prefijo en name si se codificó "COMUNA||Nombre"
            let (nm, cc) = if let Some((cn, rest)) = name.split_once("||") {
                (rest.to_owned(), com_name_to_code.get(cn).copied().unwrap_or(0))
            } else {
                (name, 0)
            };
            out.push(AbsPolyItem { bbox: bb, rings, name: nm, com_code: cc, kind, extra_zone: None, conaf_label: None });
        }
    }
    Some(out)
}

fn query_arcgis_all(
    agent: &ureq::Agent,
    layer_url: &str,
    where_clause: &str,
    out_fields: &str,
    return_geom: bool,
    page_size: usize,
    max_offset: Option<&str>,
    cache_dir: &Path,
    force: bool,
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
        let data = http_json(agent, &url, cache_dir, force)?;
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

/// Factor de escala geodésico `cos(lat) = 1 / cosh(y / R)` desde coordenada Y Web Mercator (`EPSG:3857`).
/// Convierte distancias planas Web Mercator a metros reales sobre el terreno sin funciones trigonométricas.
#[inline]
fn mercator_cos_lat(my_abs: f64) -> f32 {
    const EARTH_R: f64 = 6_378_137.0;
    let e = (my_abs / EARTH_R).exp();
    (2.0 / (e + 1.0 / e)) as f32
}

#[inline]
fn point_seg_dist_sq(px: f32, py: f32, seg: [f32; 4]) -> f32 {
    let [ax, ay, bx, by] = seg;
    let dx = bx - ax;
    let dy = by - ay;
    let l2 = dx * dx + dy * dy;
    if l2 <= 1e-9 {
        (px - ax).powi(2) + (py - ay).powi(2)
    } else {
        let t = (((px - ax) * dx + (py - ay) * dy) / l2).clamp(0.0, 1.0);
        (px - (ax + t * dx)).powi(2) + (py - (ay + t * dy)).powi(2)
    }
}

#[inline]
fn dist_point_to_rings(px: f32, py: f32, rings: &[Vec<[f32; 2]>]) -> f32 {
    let mut best_sq = f32::INFINITY;
    for r in rings {
        let n = r.len();
        for i in 0..n {
            let [ax, ay] = r[i];
            let [bx, by] = r[(i + 1) % n];
            let d2 = point_seg_dist_sq(px, py, [ax, ay, bx, by]);
            if d2 < best_sq {
                best_sq = d2;
            }
        }
    }
    best_sq.sqrt()
}

/// Grilla espacial plana de segmentos de borde para consultas exactas de distancia mínima en O(1) promedio.
struct SegmentDistGrid {
    cell_m: f32,
    segs: Vec<[f32; 4]>,
    cells: HashMap<(i32, i32), Vec<u32>>,
    oversized: Vec<u32>,
}

impl SegmentDistGrid {
    fn build(items: &[PolyItem], cell_m: f32) -> Self {
        let total_segs: usize = items
            .iter()
            .map(|it| it.rings.iter().map(|r| r.len()).sum::<usize>())
            .sum();
        let mut segs = Vec::with_capacity(total_segs);
        let mut cells: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        let mut oversized = Vec::new();
        for it in items {
            for r in &it.rings {
                let n = r.len();
                if n < 2 {
                    continue;
                }
                for i in 0..n {
                    let [ax, ay] = r[i];
                    let [bx, by] = r[(i + 1) % n];
                    let sid = segs.len() as u32;
                    segs.push([ax, ay, bx, by]);
                    let x0 = (ax.min(bx) / cell_m).floor() as i32;
                    let x1 = (ax.max(bx) / cell_m).floor() as i32;
                    let y0 = (ay.min(by) / cell_m).floor() as i32;
                    let y1 = (ay.max(by) / cell_m).floor() as i32;
                    if ((x1 - x0 + 1) as i64) * ((y1 - y0 + 1) as i64) > 64 {
                        oversized.push(sid);
                        continue;
                    }
                    for gx in x0..=x1 {
                        for gy in y0..=y1 {
                            cells.entry((gx, gy)).or_default().push(sid);
                        }
                    }
                }
            }
        }
        Self {
            cell_m,
            segs,
            cells,
            oversized,
        }
    }

    /// Devuelve la distancia mínima exacta en unidades Web Mercator a todos los anillos de `items`.
    #[inline]
    fn min_dist_mercator(&self, px: f32, py: f32, items: &[PolyItem]) -> f32 {
        if self.segs.is_empty() {
            return f32::INFINITY;
        }
        let mut best_sq = f32::INFINITY;
        for &sid in &self.oversized {
            let d2 = point_seg_dist_sq(px, py, self.segs[sid as usize]);
            if d2 < best_sq {
                best_sq = d2;
            }
        }
        let gx = (px / self.cell_m).floor() as i32;
        let gy = (py / self.cell_m).floor() as i32;
        const MAX_RING: i32 = 30;
        for ring in 0..=MAX_RING {
            if ring >= 2 {
                let lb = (ring - 1) as f32 * self.cell_m;
                if lb * lb >= best_sq {
                    return best_sq.sqrt();
                }
            }
            if ring == 0 {
                if let Some(list) = self.cells.get(&(gx, gy)) {
                    for &sid in list {
                        let d2 = point_seg_dist_sq(px, py, self.segs[sid as usize]);
                        if d2 < best_sq {
                            best_sq = d2;
                        }
                    }
                }
            } else {
                for dx in -ring..=ring {
                    for &cy in &[gy - ring, gy + ring] {
                        if let Some(list) = self.cells.get(&(gx + dx, cy)) {
                            for &sid in list {
                                let d2 = point_seg_dist_sq(px, py, self.segs[sid as usize]);
                                if d2 < best_sq {
                                    best_sq = d2;
                                }
                            }
                        }
                    }
                }
                for dy in (-ring + 1)..ring {
                    for &cx_cell in &[gx - ring, gx + ring] {
                        if let Some(list) = self.cells.get(&(cx_cell, gy + dy)) {
                            for &sid in list {
                                let d2 = point_seg_dist_sq(px, py, self.segs[sid as usize]);
                                if d2 < best_sq {
                                    best_sq = d2;
                                }
                            }
                        }
                    }
                }
            }
        }
        if best_sq.is_finite() {
            let max_checked = (MAX_RING as f32) * self.cell_m;
            if best_sq <= max_checked * max_checked {
                return best_sq.sqrt();
            }
        }
        // Fallback exacto con poda por AABB para predios a más de 30 km de cualquier polígono
        let mut best_d = best_sq.sqrt();
        for it in items {
            let dx = if px >= it.bbox[0] && px <= it.bbox[2] {
                0.0
            } else {
                (px - it.bbox[0]).abs().min((px - it.bbox[2]).abs())
            };
            let dy = if py >= it.bbox[1] && py <= it.bbox[3] {
                0.0
            } else {
                (py - it.bbox[1]).abs().min((py - it.bbox[3]).abs())
            };
            if dx * dx + dy * dy < best_d * best_d {
                let d = dist_point_to_rings(px, py, &it.rings);
                if d < best_d {
                    best_d = d;
                }
            }
        }
        best_d
    }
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

fn read_remates_raw_text(entorno_dir: &Path) -> Option<String> {
    for name in ["remates_tgr.csv", "remates_tgr.tsv", "remates_tgr.json"] {
        let p = entorno_dir.join(name);
        if p.exists() {
            if let Ok(raw) = fs::read_to_string(&p) {
                if !raw.trim().is_empty() {
                    return Some(raw);
                }
            }
        }
    }
    None
}

fn split_delimited_quoted(line: &str, delim: char) -> Vec<String> {
    let mut cols = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            if in_quotes && chars.peek() == Some(&'"') {
                cur.push('"');
                let _ = chars.next();
            } else {
                in_quotes = !in_quotes;
            }
        } else if ch == delim && !in_quotes {
            cols.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cols.push(cur.trim().to_owned());
    cols
}

fn parse_remates_csv(
    entorno_dir: &Path,
    com_name_to_code: &HashMap<String, u32>,
    role_to_idxs: &HashMap<(u32, u32, u32), Vec<u32>>,
) -> Vec<RemateRaw> {
    let Some(raw) = read_remates_raw_text(entorno_dir) else {
        return Vec::new();
    };
    parse_remates_from_text(&raw, com_name_to_code, role_to_idxs)
}

fn parse_remates_from_text(
    raw: &str,
    com_name_to_code: &HashMap<String, u32>,
    role_to_idxs: &HashMap<(u32, u32, u32), Vec<u32>>,
) -> Vec<RemateRaw> {
    let text = raw.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Vec::new();
    }
    // Soporte transparente para JSON (array directo o {"data":[...]} / {"remates":[...]})
    if text.starts_with('[') || text.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(text) {
            let arr_opt = val
                .as_array()
                .or_else(|| val.get("data").and_then(|v| v.as_array()))
                .or_else(|| val.get("remates").and_then(|v| v.as_array()))
                .or_else(|| val.get("items").and_then(|v| v.as_array()));
            if let Some(arr) = arr_opt {
                let mut out = Vec::new();
                let pick_str = |obj: &Value, keys: &[&str]| -> String {
                    for k in keys {
                        if let Some(v) = obj.get(*k) {
                            if let Some(s) = v.as_str() {
                                return s.trim().to_owned();
                            }
                            if let Some(n) = v.as_i64() {
                                return n.to_string();
                            }
                            if let Some(n) = v.as_u64() {
                                return n.to_string();
                            }
                        }
                    }
                    String::new()
                };
                for item in arr {
                    let rol_raw = pick_str(item, &["rol", "rolAvaluo", "rol_avaluo", "ROL", "ROL_AVALUO"]);
                    if rol_raw.is_empty() {
                        continue;
                    }
                    let com_raw = normalize_name(&pick_str(
                        item,
                        &["comuna", "nombreComuna", "nombre_comuna", "COMUNA"],
                    ));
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
                    let Some(pids) = role_to_idxs.get(&(com_code, man, pred)) else {
                        continue;
                    };
                    let tas = pick_str(item, &["tasacion", "montoTasacion", "monto_tasacion", "TASACION"])
                        .chars()
                        .filter(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse::<u64>()
                        .unwrap_or(0);
                    out.push(RemateRaw {
                        pids: pids.clone(),
                        tasacion: tas,
                        fecha: pick_str(item, &["fechaRemate", "fecha_remate", "fecha", "FECHA_REMATE"]),
                        expediente: pick_str(item, &["expediente", "expAdministrativo", "exp_administrativo"]),
                        tribunal: pick_str(item, &["tribunal", "juzgado", "TRIBUNAL"]),
                        url_pdf: pick_str(item, &["urlPdf", "url_pdf", "pdf"]),
                        deudor: pick_str(item, &["deudor", "nombreDeudor", "nombre_deudor"]),
                        ubicacion: pick_str(item, &["ubicacion", "ubicacionInmueble", "direccion"]),
                    });
                }
                return out;
            }
        }
    }

    let mut lines = text.lines();
    let Some(hdr_line) = lines.next() else { return Vec::new(); };
    let delim = if hdr_line.contains('\t') {
        '\t'
    } else if hdr_line.matches(';').count() > hdr_line.matches(',').count() {
        ';'
    } else {
        ','
    };
    let headers: Vec<String> = split_delimited_quoted(hdr_line, delim)
        .into_iter()
        .map(|h| normalize_name(&h).to_ascii_lowercase())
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
        let cols = split_delimited_quoted(line, delim);
        let get = |oi: Option<usize>| -> String {
            oi.and_then(|i| cols.get(i)).cloned().unwrap_or_default()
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

fn bbox_of_rings_abs(rings: &[Vec<[f64; 2]>]) -> [f64; 4] {
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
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

fn rings_from_esri_abs(geom: &Value) -> Vec<Vec<[f64; 2]>> {
    let Some(rings) = geom.get("rings").and_then(|v| v.as_array()) else { return Vec::new() };
    let mut out = Vec::new();
    for r in rings {
        let Some(arr) = r.as_array() else { continue };
        let mut pts = Vec::with_capacity(arr.len());
        for pt in arr {
            if let (Some(lon), Some(lat)) = (pt.get(0).and_then(|v| v.as_f64()), pt.get(1).and_then(|v| v.as_f64())) {
                let (mx, my) = lonlat_to_mercator(lon, lat);
                pts.push([mx, my]);
            }
        }
        if pts.len() > 3 && pts.first() == pts.last() { pts.pop(); }
        if pts.len() >= 3 { out.push(pts); }
    }
    out
}

fn rings_from_geojson_abs(geom: &Value) -> Vec<Vec<[f64; 2]>> {
    let gtype = geom.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let Some(coords) = geom.get("coordinates").and_then(|v| v.as_array()) else { return Vec::new() };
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
                pts.push([mx, my]);
            }
        }
        if pts.len() > 3 && pts.first() == pts.last() { pts.pop(); }
        if pts.len() >= 3 { out.push(pts); }
    }
    out
}

struct AbsPolyItem {
    bbox: [f64; 4],
    rings: Vec<Vec<[f64; 2]>>,
    name: String,
    com_code: u32,
    kind: u32,
    extra_zone: Option<(String, String, String)>, // (zona, nom, uperm)
    conaf_label: Option<String>,
}

impl AbsPolyItem {
    fn localize(&self, ox: f64, oy: f64, extra: u32) -> PolyItem {
        let rings: Vec<Vec<[f32; 2]>> = self
            .rings
            .iter()
            .map(|r| r.iter().map(|&[x, y]| [(x - ox) as f32, (y - oy) as f32]).collect())
            .collect();
        let bbox = [
            (self.bbox[0] - ox) as f32,
            (self.bbox[1] - oy) as f32,
            (self.bbox[2] - ox) as f32,
            (self.bbox[3] - oy) as f32,
        ];
        PolyItem {
            bbox,
            rings,
            name: self.name.clone(),
            com_code: self.com_code,
            kind: self.kind,
            extra,
        }
    }
}

#[inline]
fn bbox_overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

fn write_env2bin_v3(
    output_bin: &Path,
    origin_mx: f64,
    origin_my: f64,
    n_props: usize,
    dist_urbano: &[f32],
    prc_zone_idx: &[u32],
    frut_mask: &[u32],
    flags: &[u16],
    dist_humedal: &[u16],
    remate_idx_arr: &[u16],
    conaf_uso_idx: &[u8],
    top_species: &[String],
    conaf_uso_names: &[String],
    prc_zones_table: &[(String, String, String, String)],
    remates: &[RemateRaw],
    role_species: &HashMap<u32, BTreeSet<String>>,
    role_ciren_year: &HashMap<u32, u16>,
    urban_items: &[PolyItem],
    wetland_items: &[PolyItem],
    risk_items: &[PolyItem],
) -> Result<u64, String> {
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
    for sp in top_species {
        let (o, l) = arena.add(sp);
        frut_sp_buf.extend_from_slice(&o.to_le_bytes());
        frut_sp_buf.extend_from_slice(&l.to_le_bytes());
    }
    let mut conaf_usos_buf = Vec::with_capacity(conaf_uso_names.len() * 8);
    for u in conaf_uso_names {
        let (o, l) = arena.add(u);
        conaf_usos_buf.extend_from_slice(&o.to_le_bytes());
        conaf_usos_buf.extend_from_slice(&l.to_le_bytes());
    }
    let mut prc_zones_buf = Vec::with_capacity(prc_zones_table.len() * 32);
    for (c, z, n, up) in prc_zones_table {
        for s in [c, z, n, up] {
            let (o, l) = arena.add(s);
            prc_zones_buf.extend_from_slice(&o.to_le_bytes());
            prc_zones_buf.extend_from_slice(&l.to_le_bytes());
        }
    }
    let mut remates_buf = Vec::with_capacity(remates.len() * 60);
    for rm in remates {
        remates_buf.extend_from_slice(&rm.pids[0].to_le_bytes());
        remates_buf.extend_from_slice(&rm.tasacion.to_le_bytes());
        for s in [&rm.fecha, &rm.expediente, &rm.tribunal, &rm.url_pdf, &rm.deudor, &rm.ubicacion] {
            let (o, l) = arena.add(s);
            remates_buf.extend_from_slice(&o.to_le_bytes());
            remates_buf.extend_from_slice(&l.to_le_bytes());
        }
    }
    let mut frut_pids: Vec<u32> = role_species.keys().copied().collect();
    frut_pids.sort_unstable();
    let mut frut_texts_buf = Vec::with_capacity(frut_pids.len() * 12);
    for pid in frut_pids {
        let sp_list = role_species[&pid].iter().cloned().collect::<Vec<_>>().join(", ");
        let txt = if let Some(&yr) = role_ciren_year.get(&pid) {
            format!("{sp_list} (CIREN {yr})")
        } else {
            sp_list
        };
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
    let urban_buf = pack_ov(urban_items);
    let wet_buf = pack_ov(wetland_items);
    let risk_buf = pack_ov(risk_items);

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

    if let Some(parent) = output_bin.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = output_bin.with_extension("ebin.tmp");
    {
        let mut w = BufWriter::with_capacity(512 * 1024, File::create(&tmp).map_err(|e| format!("{e}"))?);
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
    Ok(fs::metadata(output_bin).map(|m| m.len()).unwrap_or(0))
}

fn parse_remates_lines_by_comuna(
    raw_opt: Option<&str>,
    com_name_to_code: &HashMap<String, u32>,
) -> HashMap<u32, String> {
    let Some(raw) = raw_opt else { return HashMap::new(); };
    let text = raw.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return HashMap::new();
    }
    if text.starts_with('[') || text.starts_with('{') {
        let global_hash = hash_str(text);
        return com_name_to_code.values().map(|&cc| (cc, global_hash.clone())).collect();
    }
    let mut lines = text.lines();
    let Some(hdr_line) = lines.next() else { return HashMap::new(); };
    let delim = if hdr_line.contains('\t') { '\t' } else if hdr_line.matches(';').count() > hdr_line.matches(',').count() { ';' } else { ',' };
    let headers: Vec<String> = split_delimited_quoted(hdr_line, delim)
        .into_iter()
        .map(|h| normalize_name(&h).to_ascii_lowercase())
        .collect();
    let i_com = headers.iter().position(|h| matches!(h.as_str(), "comuna" | "nombrecomuna" | "nombre comuna"));
    let i_rol = headers.iter().position(|h| matches!(h.as_str(), "rol avaluo" | "rolavaluo" | "rol"));
    let mut out: HashMap<u32, String> = HashMap::new();
    for line in lines {
        if line.trim().is_empty() { continue; }
        let cols = split_delimited_quoted(line, delim);
        let mut cc = i_com
            .and_then(|i| cols.get(i))
            .and_then(|s| com_name_to_code.get(&normalize_name(s)))
            .copied()
            .unwrap_or(0);
        if cc == 0 {
            if let Some(rs) = i_rol.and_then(|i| cols.get(i)) {
                let first = rs.split('-').next().unwrap_or("").trim();
                cc = first.parse::<u32>().ok().or_else(|| com_name_to_code.get(&normalize_name(first)).copied()).unwrap_or(0);
            }
        }
        if cc > 0 {
            let entry = out.entry(cc).or_default();
            entry.push_str(line);
            entry.push('\n');
        }
    }
    out
}

/// Pipeline sharded por comuna de **Entorno Territorial + Frutales CIREN + Remates TGR**:
/// - **Salta en 0 ms** todas las comunas cuyo `entorno.ebin` ya está al día.
/// - Descarga/lee caché HTTP 30d **únicamente para las regiones con comunas nuevas**.
/// - Aplica poda geométrica local de **25 km** alrededor de cada comuna nueva para calcular
///   distancias exactas al Radio Urbano y Humedales sin recorrer el país entero.
#[allow(clippy::too_many_arguments)]
pub fn build_entorno_comuna_shards(
    comunas_dir: &Path,
    active: &[crate::data::ActiveComunaEntry],
    entorno_dir: &Path,
    http_cache_dir: &Path,
    use_minvu: bool,
    use_ciren: bool,
    use_conaf: bool,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    if active.is_empty() || (!use_minvu && !use_ciren && !use_conaf) {
        return Ok(false);
    }
    fs::create_dir_all(entorno_dir).map_err(|e| format!("{e}"))?;
    fs::create_dir_all(http_cache_dir).map_err(|e| format!("{e}"))?;

    let mut all_com_name_to_code: HashMap<String, u32> = HashMap::new();
    for ent in active {
        all_com_name_to_code.insert(normalize_name(&ent.name), ent.code);
    }
    let remates_raw_text = read_remates_raw_text(entorno_dir);
    let remate_lines_by_com = parse_remates_lines_by_comuna(remates_raw_text.as_deref(), &all_com_name_to_code);

    // 1. Detectar comunas faltantes o desactualizadas ANTES de tocar red o datos espaciales
    let mut stale: Vec<(usize, String)> = Vec::new();
    let mut skipped = 0usize;
    for (i, ent) in active.iter().enumerate() {
        let cdir = comunas_dir.join(&ent.key);
        let roles_p = cdir.join("roles.rc2");
        let ebin_p = cdir.join("entorno.ebin");
        let meta_p = cdir.join("entorno.meta.json");
        let rem_sig = remate_lines_by_com.get(&ent.code).map(|s| hash_str(s)).unwrap_or_default();
        let sig = hash_str(&format!(
            "v3|{}|{use_minvu}|{use_ciren}|{use_conaf}|{rem_sig}",
            file_sig_s(&roles_p),
        ));
        let up_to_date = if !force && ebin_p.exists() {
            fs::read_to_string(&meta_p)
                .ok()
                .and_then(|s| serde_json::from_str::<EntornoManifest>(&s).ok())
                .map_or(false, |m| m.sig == sig)
        } else {
            false
        };
        if up_to_date {
            skipped += 1;
        } else {
            stale.push((i, sig));
        }
    }

    if stale.is_empty() {
        let _ = tx.send(EtlProgress::Log(format!(
            "Capas de entorno: {skipped} comuna(s) ya están al día."
        )));
        return Ok(false);
    }

    // 2. Cargar únicamente los shards roles.rc2 de las comunas stale y calcular sus bboxes y regiones
    let mut stale_cps: Vec<(usize, String, crate::etl_sii::ComunaParsed, [f64; 4])> = Vec::with_capacity(stale.len());
    let mut stale_regions: BTreeSet<String> = BTreeSet::new();
    let mut stale_com_norm_set: HashSet<String> = HashSet::new();
    let mut stale_com_name_to_code: HashMap<String, u32> = HashMap::new();
    let mut stale_union_bb = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];

    for (ai, sig) in stale {
        let ent = &active[ai];
        let rp = comunas_dir.join(&ent.key).join("roles.rc2");
        let Some(cp) = crate::etl_sii::load_rc2_unverified(&rp) else { continue };
        let mut cbb = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for p in &cp.props {
            cbb[0] = cbb[0].min(p.min_x);
            cbb[1] = cbb[1].min(p.min_y);
            cbb[2] = cbb[2].max(p.max_x);
            cbb[3] = cbb[3].max(p.max_y);
        }
        stale_union_bb[0] = stale_union_bb[0].min(cbb[0]);
        stale_union_bb[1] = stale_union_bb[1].min(cbb[1]);
        stale_union_bb[2] = stale_union_bb[2].max(cbb[2]);
        stale_union_bb[3] = stale_union_bb[3].max(cbb[3]);
        let nk = normalize_name(&ent.name);
        stale_com_norm_set.insert(nk.clone());
        stale_com_name_to_code.insert(nk, ent.code);
        stale_regions.insert(region_for_comuna(ent.code, &ent.name).roman.to_owned());
        stale_cps.push((ai, sig, cp, cbb));
    }
    if stale_cps.is_empty() {
        return Ok(false);
    }

    const PAD_M: f64 = 25_000.0;
    let union_padded = [
        stale_union_bb[0] - PAD_M,
        stale_union_bb[1] - PAD_M,
        stale_union_bb[2] + PAD_M,
        stale_union_bb[3] + PAD_M,
    ];

    // BBox + lista de comunas stale POR REGIÓN (pushdown exacto al servidor ArcGIS)
    let mut region_padded_bb: HashMap<String, [f64; 4]> = HashMap::new();
    let mut region_stale_comunas: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for &(ai, _, _, cbb) in &stale_cps {
        let ent = &active[ai];
        let reg_r = region_for_comuna(ent.code, &ent.name).roman.to_owned();
        let entry = region_padded_bb
            .entry(reg_r.clone())
            .or_insert([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY]);
        entry[0] = entry[0].min(cbb[0] - PAD_M);
        entry[1] = entry[1].min(cbb[1] - PAD_M);
        entry[2] = entry[2].max(cbb[2] + PAD_M);
        entry[3] = entry[3].max(cbb[3] + PAD_M);
        region_stale_comunas
            .entry(reg_r)
            .or_default()
            .push((normalize_name(&ent.name), ent.name.to_uppercase()));
    }

    let _ = tx.send(EtlProgress::Log(format!(
        "Capas de entorno: {skipped} comuna(s) al día, {} nueva(s) por actualizar.",
        stale_cps.len(),
    )));

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(45))
        .user_agent("VisorRoles/4.0 (Chile)")
        .build();

    let _ = tx.send(EtlProgress::Stage {
        label: "Descargando capas públicas (MINVU, CIREN, CONAF y Humedales)...".into(),
        frac: 0.25,
    });

    // Ejecutar las 4 fuentes EN PARALELO con pushdown espacial/WHERE por comuna
    let (
        mut urban_abs,
        prc_abs,
        risk_abs,
        ciren_by_role,
        conaf_wet_abs,
        conaf_abs,
        mma_wet_abs,
    ) = std::thread::scope(|scope| {
        let agent = &agent;
        let stale_regions = &stale_regions;
        let region_padded_bb = &region_padded_bb;
        let region_stale_comunas = &region_stale_comunas;
        let stale_com_norm_set = &stale_com_norm_set;
        let stale_com_name_to_code = &stale_com_name_to_code;

        // 1. MINVU Límites Urbanos (envelope local por región) + PRC (outFields mínimos, paralelo)
        let h_minvu = scope.spawn(move || {
            let mut u_out: Vec<AbsPolyItem> = Vec::new();
            let mut p_out: HashMap<u32, Vec<AbsPolyItem>> = HashMap::new();
            let mut r_out: HashMap<u32, Vec<AbsPolyItem>> = HashMap::new();
            if !use_minvu || cancel.load(Ordering::Relaxed) {
                return (u_out, p_out, r_out);
            }
            let mut seen_u: HashSet<(String, u32, i32, i32)> = HashSet::new();
            for reg in stale_regions {
                if cancel.load(Ordering::Relaxed) { break; }
                let Some(&rbb) = region_padded_bb.get(reg) else { continue };
                let env = bbox_mercator_to_wgs84_envelope(rbb);
                let opts = ArcgisQueryOpts {
                    where_clause: "1=1",
                    out_fields: "COM,NOM",
                    return_geom: true,
                    page_size: 2000,
                    max_offset: Some("0.00004"),
                    geom_precision: Some(4),
                    envelope_wgs84: Some(env),
                };
                if let Ok(feats) = query_arcgis_parallel(agent, MINVU_LU_NACIONAL, &opts, http_cache_dir, force, cancel) {
                    for f in feats {
                        let rings = rings_from_esri_abs(&f["geometry"]);
                        if rings.is_empty() { continue; }
                        let bb = bbox_of_rings_abs(&rings);
                        if !bbox_overlaps(bb, union_padded) { continue; }
                        let at = &f["attributes"];
                        let com_n = normalize_name(at["COM"].as_str().unwrap_or(""));
                        let nm = at["NOM"].as_str().or_else(|| at["COM"].as_str()).unwrap_or("Límite Urbano").to_owned();
                        let cc = stale_com_name_to_code.get(&com_n).copied().unwrap_or(0);
                        let key = (nm.clone(), cc, (bb[0] / 10.0) as i32, (bb[1] / 10.0) as i32);
                        if seen_u.insert(key) {
                            u_out.push(AbsPolyItem { bbox: bb, rings, name: nm, com_code: cc, kind: 0, extra_zone: None, conaf_label: None });
                        }
                    }
                }
            }

            if let Ok(ipt_cat) = http_json(agent, &format!("{MINVU_IPT_ROOT}?f=json"), http_cache_dir, force) {
                let mut prc_jobs: Vec<(String, u32, bool)> = Vec::new();
                for svc in ipt_cat["services"].as_array().cloned().unwrap_or_default() {
                    let sname = svc["name"].as_str().unwrap_or("");
                    if svc["type"].as_str() != Some("FeatureServer") || !sname.starts_with("IPT/PRC_") { continue; }
                    if !stale_regions.iter().any(|r| match_region_name(sname, r)) { continue; }
                    let svc_url = format!("{MINVU_IPT_ROOT}/{}/FeatureServer", sname.trim_start_matches("IPT/"));
                    let Ok(meta) = http_json(agent, &format!("{svc_url}?f=json"), http_cache_dir, force) else { continue };
                    for ly in meta["layers"].as_array().cloned().unwrap_or_default() {
                        if ly["geometryType"].as_str() != Some("esriGeometryPolygon") { continue; }
                        let lid = ly["id"].as_i64().unwrap_or(-1);
                        let ln_norm = normalize_name(ly["name"].as_str().unwrap_or(""));
                        let Some(mc) = stale_com_norm_set.iter().find(|c| ln_norm.contains(c.as_str())).cloned() else { continue };
                        if ln_norm.contains("ZNE") { continue; }
                        prc_jobs.push((format!("{svc_url}/{lid}"), stale_com_name_to_code[&mc], ln_norm.contains("RIESGO")));
                    }
                }
                let _ = tx.send(EtlProgress::Log(format!(
                    "  MINVU: {} límites urbanos locales, {} capas PRC.",
                    u_out.len(),
                    prc_jobs.len()
                )));
                for (url, cc, is_risk) in prc_jobs {
                    if cancel.load(Ordering::Relaxed) { break; }
                    let opts = ArcgisQueryOpts {
                        where_clause: "1=1",
                        out_fields: "ZONA,NOM,UPERM",
                        return_geom: true,
                        page_size: 2000,
                        max_offset: Some("0.00005"),
                        geom_precision: Some(4),
                        envelope_wgs84: None,
                    };
                    if let Ok(feats) = query_arcgis_parallel(agent, &url, &opts, http_cache_dir, force, cancel) {
                        for f in feats {
                            let rings = rings_from_esri_abs(&f["geometry"]);
                            if rings.is_empty() { continue; }
                            let bb = bbox_of_rings_abs(&rings);
                            let at = &f["attributes"];
                            let zona = at["ZONA"].as_str().unwrap_or("").trim().to_owned();
                            let nom = at["NOM"].as_str().unwrap_or("").trim().to_owned();
                            if is_risk {
                                let label = if !nom.is_empty() { nom } else if !zona.is_empty() { zona } else { "Área de Riesgo PRC".into() };
                                r_out.entry(cc).or_default().push(AbsPolyItem { bbox: bb, rings, name: label, com_code: cc, kind: 3, extra_zone: None, conaf_label: None });
                            } else {
                                let uperm: String = at["UPERM"].as_str().unwrap_or("").trim().chars().take(180).collect();
                                p_out.entry(cc).or_default().push(AbsPolyItem { bbox: bb, rings, name: zona.clone(), com_code: cc, kind: 0, extra_zone: Some((zona, nom, uperm)), conaf_label: None });
                            }
                        }
                    }
                }
            }
            (u_out, p_out, r_out)
        });

        // 2. CIREN Catastro Frutícola (WHERE comuna pushdown + campos mínimos + paralelo)
        let h_ciren = scope.spawn(move || {
            let mut c_out: HashMap<(u32, u32, u32), (BTreeSet<String>, u16)> = HashMap::new();
            if !use_ciren || cancel.load(Ordering::Relaxed) {
                return c_out;
            }
            if let Ok(meta) = http_json(agent, &format!("{CIREN_FRUT_ROOT}?f=json"), http_cache_dir, force) {
                let layers = meta["layers"].as_array().cloned().unwrap_or_default();
                let mut best_by_region: HashMap<String, (u16, i64)> = HashMap::new();
                for ly in &layers {
                    if ly["parentLayerId"].as_i64() != Some(54) { continue; }
                    let lid = ly["id"].as_i64().unwrap_or(-1);
                    let lname = ly["name"].as_str().unwrap_or("");
                    let yr = extract_ciren_year(lname).unwrap_or(0);
                    for reg in stale_regions {
                        if match_region_name(lname, reg) {
                            let replace = best_by_region.get(reg).map_or(true, |&(py, pid)| yr > py || (yr == py && lid > pid));
                            if replace { best_by_region.insert(reg.clone(), (yr, lid)); }
                        }
                    }
                }
                for (reg_r, (yr, lid)) in best_by_region {
                    if cancel.load(Ordering::Relaxed) { break; }
                    let ly_url = format!("{CIREN_FRUT_ROOT}/{lid}");
                    let linfo = http_json(agent, &format!("{ly_url}?f=json"), http_cache_dir, force).unwrap_or(Value::Null);
                    let fnames: Vec<String> = linfo["fields"].as_array()
                        .map(|a| a.iter().filter_map(|f| f["name"].as_str().map(str::to_owned)).collect())
                        .unwrap_or_default();
                    let com_f = fnames.iter().find(|n| n.eq_ignore_ascii_case("desccomu") || n.eq_ignore_ascii_case("comuna")).cloned();
                    let rol_f = fnames.iter().find(|n| n.eq_ignore_ascii_case("rolpredi") || n.eq_ignore_ascii_case("rol")).cloned();
                    let sp_fields: Vec<String> = fnames.iter()
                        .filter(|n| n.to_ascii_lowercase().starts_with("especie_0"))
                        .take(4)
                        .cloned()
                        .collect();
                    let out_fields_s = if com_f.is_some() && rol_f.is_some() && !sp_fields.is_empty() {
                        let mut cols = vec![com_f.clone().unwrap(), rol_f.clone().unwrap()];
                        cols.extend(sp_fields.clone());
                        cols.join(",")
                    } else {
                        "*".to_owned()
                    };
                    let max_rc = linfo["maxRecordCount"].as_u64().unwrap_or(2000).clamp(500, 2000) as usize;
                    let com_list = region_stale_comunas.get(&reg_r).map(|v| v.as_slice()).unwrap_or(&[]);
                    let where_push = if com_f.is_some() && !com_list.is_empty() && com_list.len() <= 15 {
                        build_ciren_where_clause(com_f.as_deref().unwrap(), com_list)
                    } else {
                        "1=1".to_owned()
                    };
                    let opts = ArcgisQueryOpts {
                        where_clause: &where_push,
                        out_fields: &out_fields_s,
                        return_geom: false,
                        page_size: max_rc,
                        max_offset: None,
                        geom_precision: None,
                        envelope_wgs84: None,
                    };
                    let feats = match query_arcgis_parallel(agent, &ly_url, &opts, http_cache_dir, force, cancel) {
                        Ok(v) => v,
                        Err(_) if where_push != "1=1" => {
                            let fb_opts = ArcgisQueryOpts { where_clause: "1=1", ..opts };
                            query_arcgis_parallel(agent, &ly_url, &fb_opts, http_cache_dir, force, cancel).unwrap_or_default()
                        }
                        Err(_) => Vec::new(),
                    };
                    let mut hits = 0usize;
                    for f in &feats {
                        let at = &f["attributes"];
                        let com_s = com_f.as_deref().and_then(|k| at[k].as_str())
                            .or_else(|| at["desccomu"].as_str())
                            .or_else(|| at["COMUNA"].as_str())
                            .or_else(|| at["comuna"].as_str())
                            .unwrap_or("");
                        let Some(&cc) = stale_com_name_to_code.get(&normalize_name(com_s)) else { continue };
                        let rol_s = rol_f.as_deref().and_then(|k| at[k].as_str())
                            .or_else(|| at["rolpredi"].as_str())
                            .or_else(|| at["ROL"].as_str())
                            .or_else(|| at["rol"].as_str())
                            .unwrap_or("");
                        let parts: Vec<&str> = rol_s.trim().split(|c: char| c == '-' || c == ' ').filter(|s| !s.is_empty()).collect();
                        if parts.len() < 2 { continue; }
                        let (Ok(m), Ok(p)) = (parts[parts.len() - 2].parse::<u32>(), parts[parts.len() - 1].parse::<u32>()) else { continue };
                        for col in ["especie_01", "especie_02", "especie_03", "especie_04", "ESPECIE_01", "ESPECIE_02", "ESPECIE_03", "ESPECIE_04"] {
                            let sp = normalize_name(at[col].as_str().unwrap_or(""));
                            if !sp.is_empty() && sp != "SIN DATO" && sp != "NULL" && sp != "NONE" {
                                let e = c_out.entry((cc, m, p)).or_insert_with(|| (BTreeSet::new(), 0));
                                e.0.insert(sp);
                                if yr > e.1 { e.1 = yr; }
                                hits += 1;
                            }
                        }
                    }
                    let _ = tx.send(EtlProgress::Log(format!(
                        "  Catastro frutícola CIREN {reg_r} ({yr}): {hits} predios con frutales identificados.",
                    )));
                }
            }
            c_out
        });

        // 3. CONAF Uso de la Tierra + Humedales (uso_XX MÁS RECIENTE + WHERE + envelope + 6 hilos!)
        let h_conaf = scope.spawn(move || {
            let mut w_out: Vec<AbsPolyItem> = Vec::new();
            let mut cf_out: HashMap<u32, Vec<AbsPolyItem>> = HashMap::new();
            if !use_conaf || cancel.load(Ordering::Relaxed) {
                return (w_out, cf_out);
            }
            if let Ok(meta) = http_json(agent, &format!("{CONAF_USO_ROOT}?f=json"), http_cache_dir, force) {
                for ly in meta["layers"].as_array().cloned().unwrap_or_default() {
                    if cancel.load(Ordering::Relaxed) { break; }
                    if ly["parentLayerId"].as_i64() != Some(0) { continue; }
                    let lid = ly["id"].as_i64().unwrap_or(-1);
                    let lname = ly["name"].as_str().unwrap_or("");
                    let Some(reg_r) = stale_regions.iter().find(|r| match_region_name(lname, r)) else { continue };
                    let Some(&rbb) = region_padded_bb.get(reg_r) else { continue };
                    let ly_url = format!("{CONAF_USO_ROOT}/{lid}");
                    let linfo = http_json(agent, &format!("{ly_url}?f=json"), http_cache_dir, force).unwrap_or(Value::Null);
                    let fnames: Vec<String> = linfo["fields"].as_array()
                        .map(|a| a.iter().filter_map(|f| f["name"].as_str().map(str::to_owned)).collect())
                        .unwrap_or_default();
                    let (com_field, uso_field, desc_field) = pick_latest_conaf_fields(&fnames);
                    let (Some(cf), Some(uf)) = (com_field, uso_field) else { continue };
                    let out_f = if let Some(ref df) = desc_field { format!("{cf},{uf},{df}") } else { format!("{cf},{uf}") };
                    let where_uso = format!("({uf} LIKE '02%' OR {uf} LIKE '04%' OR {uf} LIKE '05%')");
                    let max_rc = linfo["maxRecordCount"].as_u64().unwrap_or(2000).clamp(500, 2000) as usize;
                    let env = bbox_mercator_to_wgs84_envelope(rbb);
                    let opts = ArcgisQueryOpts {
                        where_clause: &where_uso,
                        out_fields: &out_f,
                        return_geom: true,
                        page_size: max_rc,
                        max_offset: Some("0.00025"),
                        geom_precision: Some(4),
                        envelope_wgs84: Some(env),
                    };
                    let feats = query_arcgis_parallel(agent, &ly_url, &opts, http_cache_dir, force, cancel)
                        .unwrap_or_default();
                    let _ = tx.send(EtlProgress::Log(format!(
                        "  Uso de suelo CONAF {reg_r}: {} sectores cargados.",
                        feats.len()
                    )));
                    for f in feats {
                        let at = &f["attributes"];
                        let code = at[&uf].as_str().unwrap_or("").trim().to_owned();
                        let cn = normalize_name(at[&cf].as_str().unwrap_or(""));
                        let opt_cc = stale_com_name_to_code.get(&cn).copied();
                        if opt_cc.is_none() && !code.starts_with("05") { continue; }
                        let rings = rings_from_esri_abs(&f["geometry"]);
                        if rings.is_empty() { continue; }
                        let bb = bbox_of_rings_abs(&rings);
                        if !bbox_overlaps(bb, union_padded) { continue; }
                        let cc = opt_cc.unwrap_or(0);
                        if code.starts_with("05") {
                            let desc = desc_field.as_ref().and_then(|df| at[df].as_str()).unwrap_or("").trim().to_owned();
                            let nm = desc.split(',').nth(1).unwrap_or("Humedal CONAF").trim().to_owned();
                            w_out.push(AbsPolyItem { bbox: bb, rings, name: nm, com_code: cc, kind: 1, extra_zone: None, conaf_label: None });
                        } else if let Some(scc) = opt_cc {
                            if code.starts_with("04") || code.starts_with("02") {
                                let (short, bit) = if code.starts_with("0402") || code.starts_with("0403") {
                                    ("Bosque Nativo".to_owned(), ENV_HAS_BOSQUE_NATIVO)
                                } else if code.starts_with("0401") {
                                    ("Plantación Forestal".to_owned(), ENV_HAS_PLANTACION)
                                } else {
                                    ("Terreno Agrícola".to_owned(), ENV_HAS_USO_AGRICOLA)
                                };
                                cf_out.entry(scc).or_default().push(AbsPolyItem { bbox: bb, rings, name: String::new(), com_code: scc, kind: bit as u32, extra_zone: None, conaf_label: Some(short) });
                            }
                        }
                    }
                }
            }
            (w_out, cf_out)
        });

        // 4. MMA Humedales Urbanos con caché binario local (MMAWET01 -> ~1 ms)
        let h_mma = scope.spawn(move || {
            if !use_conaf || cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            let mma_cache = http_cache_dir.join("mma_humedales_urbanos.zip");
            let mma_bin = http_cache_dir.join("mma_wetlands.bin");
            let fresh_zip = !force && is_fresh_file(&mma_cache, HTTP_CACHE_TTL_SECS);
            if fresh_zip {
                let (zsz, zmt) = crate::etl_sii::file_sig(&mma_cache);
                if let Some(items) = load_mma_bin(&mma_bin, zsz, zmt, union_padded, stale_com_name_to_code) {
                    return items;
                }
            }
            let zbytes_opt: Option<Vec<u8>> = if fresh_zip {
                fs::read(&mma_cache).ok()
            } else if let Ok(resp) = agent.get(MMA_HUM_ZIP).call() {
                let mut zb = Vec::new();
                if resp.into_reader().read_to_end(&mut zb).is_ok() && !zb.is_empty() {
                    let _ = fs::write(&mma_cache, &zb);
                    Some(zb)
                } else { fs::read(&mma_cache).ok() }
            } else { fs::read(&mma_cache).ok() };
            let mut all_items: Vec<AbsPolyItem> = Vec::new();
            if let Some(zbytes) = zbytes_opt {
                if let Ok(mut z) = ZipArchive::new(std::io::Cursor::new(zbytes)) {
                    for i in 0..z.len() {
                        let Ok(mut zf) = z.by_index(i) else { continue };
                        if !zf.name().to_ascii_lowercase().ends_with(".geojson") { continue; }
                        let mut s = String::new();
                        if zf.read_to_string(&mut s).is_err() { continue; }
                        if let Ok(gj) = serde_json::from_str::<Value>(&s) {
                            for f in gj["features"].as_array().cloned().unwrap_or_default() {
                                let rings = rings_from_geojson_abs(&f["geometry"]);
                                if rings.is_empty() { continue; }
                                let bb = bbox_of_rings_abs(&rings);
                                let cn = normalize_name(f["properties"]["comuna"].as_str().unwrap_or(""));
                                let nm = f["properties"]["nombre_humedal"].as_str().unwrap_or("Humedal Urbano").to_owned();
                                all_items.push(AbsPolyItem {
                                    bbox: bb,
                                    rings,
                                    name: format!("{cn}||{nm}"),
                                    com_code: 0,
                                    kind: 2,
                                    extra_zone: None,
                                    conaf_label: None,
                                });
                            }
                        }
                    }
                }
                let (zsz, zmt) = crate::etl_sii::file_sig(&mma_cache);
                let _ = save_mma_bin(&mma_bin, zsz, zmt, &all_items);
            }
            all_items
                .into_iter()
                .filter(|it| bbox_overlaps(it.bbox, union_padded))
                .map(|mut it| {
                    if let Some((cn, rest)) = it.name.split_once("||") {
                        it.com_code = stale_com_name_to_code.get(cn).copied().unwrap_or(0);
                        it.name = rest.to_owned();
                    }
                    it
                })
                .collect()
        });

        let (u, p, r) = h_minvu.join().unwrap_or_default();
        let c = h_ciren.join().unwrap_or_default();
        let (cw, cf) = h_conaf.join().unwrap_or_default();
        let mw = h_mma.join().unwrap_or_default();
        (u, p, r, c, cw, cf, mw)
    });

    let mut wet_abs = conaf_wet_abs;
    wet_abs.extend(mma_wet_abs);
    if urban_abs.is_empty() && !use_minvu { urban_abs.clear(); }

    // 6. Cruce espacial paralelo por comuna stale (con poda local de 25 km!)
    let total_s = stale_cps.len();
    let done_s = AtomicUsize::new(0);
    let next_s = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(6).min(total_s).max(1);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next_s = &next_s;
            let done_s = &done_s;
            let stale_cps = &stale_cps;
            let urban_abs = &urban_abs;
            let wet_abs = &wet_abs;
            let prc_abs = &prc_abs;
            let risk_abs = &risk_abs;
            let conaf_abs = &conaf_abs;
            let ciren_by_role = &ciren_by_role;
            let all_com_name_to_code = &all_com_name_to_code;
            let remates_raw_ref = remates_raw_text.as_deref();
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) { break; }
                let si = next_s.fetch_add(1, Ordering::Relaxed);
                if si >= total_s { break; }
                let (ai, ref sig, ref cp, cbb) = stale_cps[si];
                let ent = &active[ai];
                let ox = cp.origin_mx;
                let oy = cp.origin_my;
                let cos_lat = mercator_cos_lat(oy);
                let n_props = cp.props.len();
                let pad_bb = [cbb[0] - PAD_M, cbb[1] - PAD_M, cbb[2] + PAD_M, cbb[3] + PAD_M];

                // Recorte local 25 km para distancias exactas en bordes
                let local_urban: Vec<PolyItem> = urban_abs.iter().filter(|it| bbox_overlaps(it.bbox, pad_bb)).map(|it| it.localize(ox, oy, 0)).collect();
                let local_wet: Vec<PolyItem> = wet_abs.iter().filter(|it| bbox_overlaps(it.bbox, pad_bb)).map(|it| it.localize(ox, oy, 0)).collect();
                let local_risk: Vec<PolyItem> = risk_abs.get(&ent.code).map(|v| v.iter().map(|it| it.localize(ox, oy, 0)).collect()).unwrap_or_default();
                let mut prc_zones_table: Vec<(String, String, String, String)> = Vec::new();
                let mut prc_map: HashMap<(String, String), u32> = HashMap::new();
                let local_prc: Vec<PolyItem> = prc_abs.get(&ent.code).map(|v| {
                    v.iter().map(|it| {
                        let zi = if let Some((ref z, ref n, ref up)) = it.extra_zone {
                            *prc_map.entry((z.clone(), n.clone())).or_insert_with(|| {
                                let id = prc_zones_table.len() as u32;
                                prc_zones_table.push((normalize_name(&ent.name), z.clone(), n.clone(), up.clone()));
                                id
                            })
                        } else { u32::MAX };
                        it.localize(ox, oy, zi)
                    }).collect()
                }).unwrap_or_default();
                let mut conaf_uso_names: Vec<String> = Vec::new();
                let mut conaf_map: HashMap<String, u32> = HashMap::new();
                let local_conaf: Vec<PolyItem> = conaf_abs.get(&ent.code).map(|v| {
                    v.iter().map(|it| {
                        let lbl = it.conaf_label.clone().unwrap_or_default();
                        let ui = *conaf_map.entry(lbl.clone()).or_insert_with(|| {
                            let id = conaf_uso_names.len() as u32;
                            if id < 254 { conaf_uso_names.push(lbl); }
                            id.min(253)
                        });
                        it.localize(ox, oy, ui)
                    }).collect()
                }).unwrap_or_default();

                let urban_grid = PolyGrid::build(&local_urban, 1000.0);
                let wet_grid = PolyGrid::build(&local_wet, 1000.0);
                let urban_seg_grid = SegmentDistGrid::build(&local_urban, 1000.0);
                let wet_seg_grid = SegmentDistGrid::build(&local_wet, 1000.0);
                let prc_grid = PolyGrid::build(&local_prc, 500.0);
                let risk_grid = PolyGrid::build(&local_risk, 500.0);
                let conaf_grid = PolyGrid::build(&local_conaf, 1000.0);

                let mut dist_urbano = vec![-1.0_f32; n_props];
                let mut prc_zone_idx = vec![u32::MAX; n_props];
                let mut frut_mask = vec![0u32; n_props];
                let mut flags = vec![0u16; n_props];
                let mut dist_humedal = vec![u16::MAX; n_props];
                let mut remate_idx_arr = vec![u16::MAX; n_props];
                let mut conaf_uso_idx = vec![255u8; n_props];

                let mut role_to_idxs: HashMap<(u32, u32, u32), Vec<u32>> = HashMap::with_capacity(n_props);
                let mut role_species: HashMap<u32, BTreeSet<String>> = HashMap::new();
                let mut role_ciren_year: HashMap<u32, u16> = HashMap::new();
                let mut sp_counter: HashMap<String, usize> = HashMap::new();

                for (li, p) in cp.props.iter().enumerate() {
                    let rk = (ent.code, p.manzana, p.predio);
                    role_to_idxs.entry(rk).or_default().push(li as u32);
                    if let Some((sps, yr)) = ciren_by_role.get(&rk) {
                        role_species.insert(li as u32, sps.clone());
                        if *yr > 0 { role_ciren_year.insert(li as u32, *yr); }
                        for sp in sps { *sp_counter.entry(sp.clone()).or_insert(0) += 1; }
                    }
                    let cx = (0.5 * (p.min_x + p.max_x) - ox) as f32;
                    let cy = (0.5 * (p.min_y + p.max_y) - oy) as f32;
                    let gx = (cx / urban_grid.cell_m).floor() as i32;
                    let gy = (cy / urban_grid.cell_m).floor() as i32;

                    let mut in_u = false;
                    for &ui in urban_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(urban_grid.oversized.iter()) {
                        let it = &local_urban[ui];
                        if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                            in_u = true; break;
                        }
                    }
                    if in_u {
                        dist_urbano[li] = 0.0;
                        flags[li] |= ENV_IN_URBANO;
                    } else if !local_urban.is_empty() {
                        let best_d = urban_seg_grid.min_dist_mercator(cx, cy, &local_urban);
                        if best_d.is_finite() {
                            dist_urbano[li] = best_d * cos_lat;
                        }
                    }

                    let mut in_h = false;
                    for &wi in wet_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(wet_grid.oversized.iter()) {
                        let it = &local_wet[wi];
                        if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                            in_h = true; break;
                        }
                    }
                    if in_h {
                        dist_humedal[li] = 0;
                        flags[li] |= ENV_IN_HUMEDAL | ENV_NEAR_HUMEDAL_200;
                    } else if !local_wet.is_empty() {
                        let best_d = wet_seg_grid.min_dist_mercator(cx, cy, &local_wet);
                        if best_d.is_finite() {
                            let dm = (best_d * cos_lat).round().min(65535.0) as u16;
                            dist_humedal[li] = dm;
                            if dm <= 200 {
                                flags[li] |= ENV_NEAR_HUMEDAL_200;
                            }
                        }
                    }

                    let pgx = (cx / prc_grid.cell_m).floor() as i32;
                    let pgy = (cy / prc_grid.cell_m).floor() as i32;
                    for &pi in prc_grid.map.get(&(pgx, pgy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(prc_grid.oversized.iter()) {
                        let it = &local_prc[pi];
                        if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                            prc_zone_idx[li] = it.extra; break;
                        }
                    }
                    for &ri in risk_grid.map.get(&(pgx, pgy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(risk_grid.oversized.iter()) {
                        let it = &local_risk[ri];
                        if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                            flags[li] |= ENV_IN_PRC_RIESGO; break;
                        }
                    }
                    for &ci in conaf_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(conaf_grid.oversized.iter()) {
                        let it = &local_conaf[ci];
                        if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                            conaf_uso_idx[li] = it.extra as u8;
                            flags[li] |= it.kind as u16;
                            break;
                        }
                    }
                }

                // Frutales top 31 locales
                let mut sp_vec: Vec<(String, usize)> = sp_counter.into_iter().collect();
                sp_vec.sort_by(|a, b| b.1.cmp(&a.1));
                let top_species: Vec<String> = sp_vec.into_iter().take(31).map(|(s, _)| s).collect();
                let sp_to_bit: HashMap<&str, u32> = top_species.iter().enumerate().map(|(i, s)| (s.as_str(), 1u32 << i)).collect();
                for (&pid, sps) in &role_species {
                    let mut mask = 0u32;
                    for sp in sps { mask |= sp_to_bit.get(sp.as_str()).copied().unwrap_or(1u32 << 31); }
                    frut_mask[pid as usize] = mask;
                    flags[pid as usize] |= ENV_HAS_FRUTAL;
                }

                // Remates locales de esta comuna (desde buffer en memoria, 0 lecturas de disco por comuna)
                let remates: Vec<RemateRaw> = remates_raw_ref
                    .map(|txt| parse_remates_from_text(txt, all_com_name_to_code, &role_to_idxs))
                    .unwrap_or_default();
                for (ri, rm) in remates.iter().enumerate() {
                    if ri >= 65535 { break; }
                    for &pid in &rm.pids {
                        flags[pid as usize] |= ENV_EN_REMATE_TGR;
                        remate_idx_arr[pid as usize] = ri as u16;
                    }
                }

                let local_cbb = [
                    (cbb[0] - ox) as f32,
                    (cbb[1] - oy) as f32,
                    (cbb[2] - ox) as f32,
                    (cbb[3] - oy) as f32,
                ];
                let belongs_here = |it: &PolyItem| -> bool {
                    if it.com_code == ent.code {
                        return true;
                    }
                    if it.com_code == 0 {
                        let mx = 0.5 * (it.bbox[0] + it.bbox[2]);
                        let my = 0.5 * (it.bbox[1] + it.bbox[3]);
                        return mx >= local_cbb[0]
                            && mx <= local_cbb[2]
                            && my >= local_cbb[1]
                            && my <= local_cbb[3];
                    }
                    false
                };
                let own_urban: Vec<PolyItem> = local_urban.into_iter().filter(belongs_here).collect();
                let own_wet: Vec<PolyItem> = local_wet.into_iter().filter(belongs_here).collect();

                let cdir = comunas_dir.join(&ent.key);
                let ebin_p = cdir.join("entorno.ebin");
                let meta_p = cdir.join("entorno.meta.json");
                if let Ok(sz) = write_env2bin_v3(
                    &ebin_p, ox, oy, n_props,
                    &dist_urbano, &prc_zone_idx, &frut_mask, &flags, &dist_humedal, &remate_idx_arr, &conaf_uso_idx,
                    &top_species, &conaf_uso_names, &prc_zones_table, &remates,
                    &role_species, &role_ciren_year,
                    &own_urban, &own_wet, &local_risk,
                ) {
                    if let Ok(j) = serde_json::to_string(&EntornoManifest { sig: sig.clone(), size: sz }) {
                        let _ = fs::write(&meta_p, j);
                    }
                }
                let d = done_s.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = tx.send(EtlProgress::Stage {
                    label: format!("Analizando entorno territorial ({d}/{total_s}): {}", ent.name),
                    frac: 0.7 + 0.3 * (d as f32 / total_s as f32),
                });
            });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    let _ = tx.send(EtlProgress::Log(format!(
        "Capas de entorno listas: {skipped} comuna(s) reutilizadas, {total_s} nueva(s) actualizadas."
    )));
    Ok(true)
}

/// Construye `entorno_v2.bin` (`ENV2BIN1` v3) para **cualquier región de Chile**,
/// con caché HTTP local (30 días), selección automática del último año CIREN por región
/// y cruce espacial paralelo.
#[allow(clippy::too_many_arguments)]
pub fn build_entorno_national(
    roles_bin: &Path,
    entorno_dir: &Path,
    http_cache_dir: &Path,
    output_bin: &Path,
    use_minvu: bool,
    use_ciren: bool,
    use_conaf: bool,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    fs::create_dir_all(entorno_dir).map_err(|e| format!("{e}"))?;
    fs::create_dir_all(http_cache_dir).map_err(|e| format!("{e}"))?;

    let rem_csv = entorno_dir.join("remates_tgr.csv");
    let rem_tsv = entorno_dir.join("remates_tgr.tsv");
    let build_sig = hash_str(&format!(
        "{}|{}|{}|{}|{}|{}",
        file_sig_s(roles_bin),
        use_minvu,
        use_ciren,
        use_conaf,
        file_sig_s(&rem_csv),
        file_sig_s(&rem_tsv),
    ));
    let manifest_p = output_bin.parent().unwrap_or(Path::new(".")).join(".entorno_manifest.json");
    if !force && output_bin.exists() {
        if let Ok(raw) = fs::read_to_string(&manifest_p) {
            if let Ok(mf) = serde_json::from_str::<EntornoManifest>(&raw) {
                let cur_sz = fs::metadata(output_bin).map(|m| m.len()).unwrap_or(0);
                if mf.sig == build_sig && mf.size == cur_sz {
                    let _ = tx.send(EtlProgress::Log("entorno_v2.bin ya está al día (caché exacto).".into()));
                    return Ok(false);
                }
            }
        }
    }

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
    let mut role_ciren_year: HashMap<u32, u16> = HashMap::new();
    let mut species_counter: HashMap<String, usize> = HashMap::new();

    // 1. MINVU Nacional (Limites Urbanos + PRC por región)
    if use_minvu {
        if cancel.load(Ordering::Relaxed) { return Err("Operación cancelada por el usuario.".into()); }
        let _ = tx.send(EtlProgress::Stage { label: "Entorno: MINVU Límites Urbanos (caché/nacional)...".into(), frac: 0.1 });
        let all_lu = query_arcgis_all(&agent, MINVU_LU_NACIONAL, "1=1", "COM,NOM", true, 1500, Some("0.00004"), http_cache_dir, force)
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

        if let Ok(ipt_cat) = http_json(&agent, &format!("{MINVU_IPT_ROOT}?f=json"), http_cache_dir, force) {
            let services = ipt_cat["services"].as_array().cloned().unwrap_or_default();
            for svc in services {
                if cancel.load(Ordering::Relaxed) { return Err("Operación cancelada por el usuario.".into()); }
                let sname = svc["name"].as_str().unwrap_or("");
                let stype = svc["type"].as_str().unwrap_or("");
                if stype != "FeatureServer" || !sname.starts_with("IPT/PRC_") { continue; }
                if !active_regions.iter().any(|r| match_region_name(sname, r)) { continue; }
                let svc_url = format!("{MINVU_IPT_ROOT}/{}/FeatureServer", sname.trim_start_matches("IPT/"));
                let Ok(meta) = http_json(&agent, &format!("{svc_url}?f=json"), http_cache_dir, force) else { continue };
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
                    let feats = query_arcgis_all(&agent, &format!("{svc_url}/{lid}"), "1=1", "*", true, 1500, Some("0.00005"), http_cache_dir, force)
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

    // 2. CIREN Catastro Frutícola (elige SIEMPRE la capa del año más reciente por región)
    if use_ciren {
        if cancel.load(Ordering::Relaxed) { return Err("Operación cancelada por el usuario.".into()); }
        let _ = tx.send(EtlProgress::Stage { label: "Entorno: CIREN Catastro Frutícola (último año por región)...".into(), frac: 0.35 });
        if let Ok(meta) = http_json(&agent, &format!("{CIREN_FRUT_ROOT}?f=json"), http_cache_dir, force) {
            let layers = meta["layers"].as_array().cloned().unwrap_or_default();
            // Elegir la capa con año más alto para cada región activa
            let mut best_by_region: HashMap<String, (u16, i64, String)> = HashMap::new();
            for ly in &layers {
                if ly["parentLayerId"].as_i64() != Some(54) { continue; }
                let lid = ly["id"].as_i64().unwrap_or(-1);
                let lname = ly["name"].as_str().unwrap_or("");
                let yr = extract_ciren_year(lname).unwrap_or(0);
                for reg in &active_regions {
                    if match_region_name(lname, reg) {
                        let replace = best_by_region
                            .get(reg)
                            .map_or(true, |&(prev_yr, prev_id, _)| yr > prev_yr || (yr == prev_yr && lid > prev_id));
                        if replace {
                            best_by_region.insert(reg.clone(), (yr, lid, lname.to_owned()));
                        }
                    }
                }
            }
            let mut picked: Vec<(String, u16, i64)> = best_by_region
                .into_iter()
                .map(|(r, (y, id, _))| (r, y, id))
                .collect();
            picked.sort_by(|a, b| a.0.cmp(&b.0));

            for (reg_roman, yr, lid) in picked {
                if cancel.load(Ordering::Relaxed) { return Err("Operación cancelada por el usuario.".into()); }
                let feats = query_arcgis_all(&agent, &format!("{CIREN_FRUT_ROOT}/{lid}"), "1=1", "*", false, 2000, None, http_cache_dir, force)
                    .unwrap_or_default();
                let mut matched_reg = 0usize;
                for f in &feats {
                    let at = &f["attributes"];
                    let com_str = at["desccomu"].as_str().or_else(|| at["COMUNA"].as_str()).or_else(|| at["comuna"].as_str()).unwrap_or("");
                    let Some(&cc) = com_name_to_code.get(&normalize_name(com_str)) else { continue };
                    let rol_s = at["rolpredi"].as_str().or_else(|| at["ROL"].as_str()).or_else(|| at["rol"].as_str()).unwrap_or("");
                    let parts: Vec<&str> = rol_s.trim().split(|c: char| c == '-' || c == ' ').filter(|s| !s.is_empty()).collect();
                    if parts.len() < 2 { continue; }
                    let (Ok(m), Ok(p)) = (parts[parts.len() - 2].parse::<u32>(), parts[parts.len() - 1].parse::<u32>()) else { continue };
                    let Some(pids) = role_to_idxs.get(&(cc, m, p)) else { continue };
                    for col in ["especie_01", "especie_02", "especie_03", "especie_04", "ESPECIE_01", "ESPECIE_02", "ESPECIE_03", "ESPECIE_04"] {
                        let sp = normalize_name(at[col].as_str().unwrap_or(""));
                        if !sp.is_empty() && sp != "SIN DATO" && sp != "NULL" && sp != "NONE" {
                            *species_counter.entry(sp.clone()).or_insert(0) += 1;
                            for &pid in pids {
                                role_species.entry(pid).or_default().insert(sp.clone());
                                if yr > 0 {
                                    let entry_y = role_ciren_year.entry(pid).or_insert(yr);
                                    if yr > *entry_y { *entry_y = yr; }
                                }
                            }
                            matched_reg += 1;
                        }
                    }
                }
                let yr_lbl = if yr > 0 { yr.to_string() } else { "s/año".into() };
                let _ = tx.send(EtlProgress::Log(format!("  CIREN {reg_roman}: año {yr_lbl} ({} reg. fuente, {matched_reg} cruces).", feats.len())));
            }
        }
        let _ = tx.send(EtlProgress::Log(format!("  CIREN total: {} predios frutícolas cruzados por ROL.", role_species.len())));
    }

    // 3. CONAF Uso de la Tierra + MMA Humedales Urbanos
    if use_conaf {
        if cancel.load(Ordering::Relaxed) { return Err("Operación cancelada por el usuario.".into()); }
        let _ = tx.send(EtlProgress::Stage { label: "Entorno: CONAF Uso de la Tierra y MMA Humedales...".into(), frac: 0.6 });
        if let Ok(meta) = http_json(&agent, &format!("{CONAF_USO_ROOT}?f=json"), http_cache_dir, force) {
            let layers = meta["layers"].as_array().cloned().unwrap_or_default();
            for ly in layers {
                if cancel.load(Ordering::Relaxed) { return Err("Operación cancelada por el usuario.".into()); }
                if ly["parentLayerId"].as_i64() != Some(0) { continue; }
                let lid = ly["id"].as_i64().unwrap_or(-1);
                let lname = ly["name"].as_str().unwrap_or("");
                if !active_regions.iter().any(|r| match_region_name(lname, r)) { continue; }
                // Descubrir nombre del campo de comuna y uso dinámicamente
                let linfo = http_json(&agent, &format!("{CONAF_USO_ROOT}/{lid}?f=json"), http_cache_dir, force).unwrap_or(Value::Null);
                let fnames: Vec<String> = linfo["fields"].as_array()
                    .map(|a| a.iter().filter_map(|f| f["name"].as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                let com_field = fnames.iter().find(|n| n.eq_ignore_ascii_case("nom_com") || n.eq_ignore_ascii_case("comuna")).cloned();
                let uso_field = fnames.iter().find(|n| n.to_ascii_lowercase().starts_with("uso_2") || n.to_ascii_lowercase().starts_with("uso_1")).cloned();
                let desc_field = fnames.iter().find(|n| n.to_ascii_lowercase().starts_with("des_uso_")).cloned();
                let (Some(cf), Some(uf)) = (com_field, uso_field) else { continue };
                let out_f = if let Some(ref df) = desc_field { format!("{cf},{uf},{df}") } else { format!("{cf},{uf}") };
                let feats = query_arcgis_all(&agent, &format!("{CONAF_USO_ROOT}/{lid}"), "1=1", &out_f, true, 1500, Some("0.00025"), http_cache_dir, force)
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
        // MMA Humedales Urbanos nacional (con caché en disco de 30 días)
        let mma_cache = http_cache_dir.join("mma_humedales_urbanos.zip");
        let zbytes_opt: Option<Vec<u8>> = if !force && is_fresh_file(&mma_cache, HTTP_CACHE_TTL_SECS) {
            fs::read(&mma_cache).ok()
        } else if let Ok(resp) = agent.get(MMA_HUM_ZIP).call() {
            let mut zb = Vec::new();
            if resp.into_reader().read_to_end(&mut zb).is_ok() && !zb.is_empty() {
                let _ = fs::write(&mma_cache, &zb);
                Some(zb)
            } else {
                fs::read(&mma_cache).ok()
            }
        } else {
            fs::read(&mma_cache).ok()
        };
        if let Some(zbytes) = zbytes_opt {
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
        let _ = tx.send(EtlProgress::Log(format!("  CONAF/MMA: {} humedales, {} polígonos bosque/agrícola.", wetland_items.len(), conaf_items.len())));
    }

    // 4. Remates TGR locales si existe CSV/TSV/JSON
    let remates = parse_remates_csv(entorno_dir, &com_name_to_code, &role_to_idxs);
    let _ = tx.send(EtlProgress::Stage { label: "Analizando entorno territorial de los predios...".into(), frac: 0.85 });

    // Cruce espacial paralelo con grillas de polígonos y segmentos
    let urban_grid = PolyGrid::build(&urban_items, 1000.0);
    let wet_grid = PolyGrid::build(&wetland_items, 1000.0);
    let urban_seg_grid = SegmentDistGrid::build(&urban_items, 1000.0);
    let wet_seg_grid = SegmentDistGrid::build(&wetland_items, 1000.0);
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

    let n_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
        .max(1);
    let chunk_size = (n_props + n_workers - 1) / n_workers;
    if chunk_size > 0 {
        let du_chunks = dist_urbano.chunks_mut(chunk_size);
        let pz_chunks = prc_zone_idx.chunks_mut(chunk_size);
        let fl_chunks = flags.chunks_mut(chunk_size);
        let dh_chunks = dist_humedal.chunks_mut(chunk_size);
        let cu_chunks = conaf_uso_idx.chunks_mut(chunk_size);
        let bb_chunks = ds.bboxes.chunks(chunk_size);

        std::thread::scope(|scope| {
            for (du_c, pz_c, fl_c, dh_c, cu_c, bb_c) in itertools_zip6(du_chunks, pz_chunks, fl_chunks, dh_chunks, cu_chunks, bb_chunks) {
                let urban_items = &urban_items;
                let wetland_items = &wetland_items;
                let risk_items = &risk_items;
                let prc_items = &prc_items;
                let conaf_items = &conaf_items;
                let urban_grid = &urban_grid;
                let wet_grid = &wet_grid;
                let urban_seg_grid = &urban_seg_grid;
                let wet_seg_grid = &wet_seg_grid;
                let risk_grid = &risk_grid;
                let prc_grid = &prc_grid;
                let conaf_grid = &conaf_grid;
                scope.spawn(move || {
                    for li in 0..bb_c.len() {
                        let b = bb_c[li];
                        let cx = 0.5 * (b[0] + b[2]);
                        let cy = 0.5 * (b[1] + b[3]);
                        let cos_lat = mercator_cos_lat(origin_my + cy as f64);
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
                            du_c[li] = 0.0;
                            fl_c[li] |= ENV_IN_URBANO;
                        } else if !urban_items.is_empty() {
                            let best_d = urban_seg_grid.min_dist_mercator(cx, cy, urban_items);
                            if best_d.is_finite() {
                                du_c[li] = best_d * cos_lat;
                            }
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
                            dh_c[li] = 0;
                            fl_c[li] |= ENV_IN_HUMEDAL | ENV_NEAR_HUMEDAL_200;
                        } else if !wetland_items.is_empty() {
                            let best_d = wet_seg_grid.min_dist_mercator(cx, cy, wetland_items);
                            if best_d.is_finite() {
                                let dm = (best_d * cos_lat).round().min(65535.0) as u16;
                                dh_c[li] = dm;
                                if dm <= 200 {
                                    fl_c[li] |= ENV_NEAR_HUMEDAL_200;
                                }
                            }
                        }

                        // PRC & Riesgo
                        let pgx = (cx / prc_grid.cell_m).floor() as i32;
                        let pgy = (cy / prc_grid.cell_m).floor() as i32;
                        for &pi in prc_grid.map.get(&(pgx, pgy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(prc_grid.oversized.iter()) {
                            let it = &prc_items[pi];
                            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                                pz_c[li] = it.extra;
                                break;
                            }
                        }
                        for &ri in risk_grid.map.get(&(pgx, pgy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(risk_grid.oversized.iter()) {
                            let it = &risk_items[ri];
                            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                                fl_c[li] |= ENV_IN_PRC_RIESGO;
                                break;
                            }
                        }

                        // CONAF Uso
                        for &ci in conaf_grid.map.get(&(gx, gy)).map(|v| v.as_slice()).unwrap_or(&[]).iter().chain(conaf_grid.oversized.iter()) {
                            let it = &conaf_items[ci];
                            if cx >= it.bbox[0] && cx <= it.bbox[2] && cy >= it.bbox[1] && cy <= it.bbox[3] && point_in_rings(cx, cy, &it.rings) {
                                cu_c[li] = it.extra as u8;
                                fl_c[li] |= it.kind as u16;
                                break;
                            }
                        }
                    }
                });
            }
        });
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
        let sp_list = role_species[&pid].iter().cloned().collect::<Vec<_>>().join(", ");
        let txt = if let Some(&yr) = role_ciren_year.get(&pid) {
            format!("{sp_list} (CIREN {yr})")
        } else {
            sp_list
        };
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
    let sz = fs::metadata(output_bin).map(|m| m.len()).unwrap_or(0);
    if let Ok(j) = serde_json::to_string_pretty(&EntornoManifest { sig: build_sig, size: sz }) {
        let _ = fs::write(&manifest_p, j);
    }
    let _ = tx.send(EtlProgress::Log(format!(
        "Capas de entorno nacionales listas ({} remates TGR asociados).",
        remates.len()
    )));
    Ok(true)
}

fn itertools_zip6<A, B, C, D, E, F>(
    a: impl Iterator<Item = A>,
    b: impl Iterator<Item = B>,
    c: impl Iterator<Item = C>,
    d: impl Iterator<Item = D>,
    e: impl Iterator<Item = E>,
    f: impl Iterator<Item = F>,
) -> impl Iterator<Item = (A, B, C, D, E, F)> {
    a.zip(b)
        .zip(c)
        .zip(d)
        .zip(e)
        .zip(f)
        .map(|(((((va, vb), vc), vd), ve), vf)| (va, vb, vc, vd, ve, vf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_ciren_year_parses_latest_year() {
        assert_eq!(
            extract_ciren_year("REGIÓN DE VALPARAÍSO // PRODUCTORES FRUTÍCOLAS (CIREN 2025)"),
            Some(2025)
        );
        assert_eq!(
            extract_ciren_year("REGIÓN DEL MAULE // PRODUCTORES FRUTÍCOLAS (CIREN 2024)"),
            Some(2024)
        );
        assert_eq!(
            extract_ciren_year("REGIÓN DE AYSÉN // PRODUCTORES FRUTÍCOLAS (CIREN 2022)"),
            Some(2022)
        );
        assert_eq!(extract_ciren_year("SIN AÑO"), None);
    }

    #[test]
    fn pick_latest_conaf_fields_chooses_highest_year() {
        let fields: Vec<String> = [
            "objectid", "uso_01", "des_uso_01", "uso_13", "des_uso_13", "uso_21", "des_uso_21", "nom_com",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (com, uso, desc) = pick_latest_conaf_fields(&fields);
        assert_eq!(com.as_deref(), Some("nom_com"));
        assert_eq!(uso.as_deref(), Some("uso_21"));
        assert_eq!(desc.as_deref(), Some("des_uso_21"));
    }

    #[test]
    fn ciren_where_clause_includes_accent_and_unaccented_variants() {
        let w = build_ciren_where_clause(
            "desccomu",
            &[
                ("CHILLAN".into(), "CHILLÁN".into()),
                ("O'HIGGINS".into(), "O'HIGGINS".into()),
            ],
        );
        assert!(w.contains("'CHILLAN'"));
        assert!(w.contains("'CHILLÁN'"));
        assert!(w.contains("'O''HIGGINS'"));
        assert!(w.starts_with("UPPER(desccomu) IN ("));
    }

    #[test]
    fn mma_binary_cache_roundtrip() {
        let tmp = std::env::temp_dir().join("visor_mma_bin_test.bin");
        let _ = fs::remove_file(&tmp);
        let items = vec![
            AbsPolyItem {
                bbox: [10.0, 20.0, 30.0, 40.0],
                rings: vec![vec![[10.0, 20.0], [30.0, 20.0], [20.0, 40.0]]],
                name: "VALDIVIA||Humedal Prueba".into(),
                com_code: 0,
                kind: 2,
                extra_zone: None,
                conaf_label: None,
            },
            AbsPolyItem {
                bbox: [1000.0, 2000.0, 1010.0, 2010.0],
                rings: vec![vec![[1000.0, 2000.0], [1010.0, 2000.0], [1005.0, 2010.0]]],
                name: "ARICA||Lejano".into(),
                com_code: 0,
                kind: 2,
                extra_zone: None,
                conaf_label: None,
            },
        ];
        save_mma_bin(&tmp, 555, 666, &items).unwrap();
        let mut map = HashMap::new();
        map.insert("VALDIVIA".to_owned(), 14101u32);
        assert!(load_mma_bin(&tmp, 556, 666, [0.0, 0.0, 50.0, 50.0], &map).is_none());
        let got = load_mma_bin(&tmp, 555, 666, [0.0, 0.0, 50.0, 50.0], &map).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "Humedal Prueba");
        assert_eq!(got[0].com_code, 14101);
        let _ = fs::remove_file(&tmp);
    }
}

