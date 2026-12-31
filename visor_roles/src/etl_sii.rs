//! Pipeline nativo en Rust: descarga cartografía digital oficial del SII (`sii.cl`),
//! lee GeoPackages (`*_POLIGONOS.gpkg` y `*_PUNTOS.gpkg`) con `rusqlite`, reproyecta
//! todos los husos UTM de Chile (`19S`, `18S`, `17S`, `12S`, `4326`, `3857`) y genera
//! `roles.bin` (`ROLESBN1`) con caché incremental por manifiesto.

use crate::chile::{lonlat_to_mercator, source_to_lonlat, ComunaMeta, REGIONS};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::Duration;
use zip::ZipArchive;

const SII_DL_PREFIX: &str = "https://www.sii.cl/servicios_online/download_cd/";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
const SII_ZIP_TTL_SECS: u64 = 30 * 86_400; // 30 días: reutiliza ZIP local sin consultar la red
const RC2_MAGIC: &[u8; 8] = b"ROLESCM2";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SiiCacheEntry {
    #[serde(default)]
    etag: String,
    #[serde(default)]
    last_modified: String,
    #[serde(default)]
    content_length: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct RolesManifest {
    sig: String,
    size: u64,
}

pub enum EtlProgress {
    Stage { label: String, frac: f32 },
    Log(String),
    Done {
        ok: bool,
        message: String,
        roles_updated: bool,
        catastro_updated: bool,
        entorno_updated: bool,
    },
}

fn send_stage(tx: &Sender<EtlProgress>, label: impl Into<String>, frac: f32) {
    let _ = tx.send(EtlProgress::Stage {
        label: label.into(),
        frac: frac.clamp(0.0, 1.0),
    });
}

fn send_log(tx: &Sender<EtlProgress>, msg: impl Into<String>) {
    let _ = tx.send(EtlProgress::Log(msg.into()));
}

/// Descarga incrementalmente (en paralelo, hasta 4 hilos) las comunas seleccionadas desde `sii.cl` hacia `zips_dir`.
#[allow(dead_code)]
pub fn download_sii_zips(
    selected: &[&'static ComunaMeta],
    zips_dir: &Path,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(zips_dir)
        .map_err(|e| format!("No se pudo crear {}: {e}", zips_dir.display()))?;

    let cache_path = zips_dir.join(".sii_cache.json");
    let cache: HashMap<String, SiiCacheEntry> = fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let total = selected.len();
    if total == 0 {
        return Err("No hay comunas seleccionadas para descargar.".into());
    }

    let next_idx = AtomicUsize::new(0);
    let done_cnt = AtomicUsize::new(0);
    let downloaded_cnt = AtomicUsize::new(0);
    let up_to_date_cnt = AtomicUsize::new(0);
    let error_cnt = AtomicUsize::new(0);
    let cache_m = Mutex::new(cache);
    let results_m: Mutex<Vec<Option<PathBuf>>> = Mutex::new(vec![None; total]);
    let workers = 8.min(total);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next_idx = &next_idx;
            let done_cnt = &done_cnt;
            let downloaded_cnt = &downloaded_cnt;
            let up_to_date_cnt = &up_to_date_cnt;
            let error_cnt = &error_cnt;
            let cache_m = &cache_m;
            let results_m = &results_m;
            scope.spawn(move || {
                let agent = ureq::AgentBuilder::new()
                    .timeout_connect(Duration::from_secs(15))
                    .timeout_read(Duration::from_secs(90))
                    .user_agent(UA)
                    .build();

                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= total {
                        break;
                    }
                    let cm = selected[idx];
                    let code = format!("{}_{}", REGIONS[cm.region_idx as usize].roman, cm.slug);
                    let url = format!("{SII_DL_PREFIX}{code}.zip");
                    let dest = zips_dir.join(format!("{code}.zip"));
                    let part = zips_dir.join(format!("{code}.zip.part"));

                    let dest_size = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
                    let dest_age_secs = fs::metadata(&dest)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(u64::MAX);
                    let mut got_zip = false;

                    // Reutilización local instantánea sin red si el ZIP tiene menos de 30 días
                    if !force && dest_size > 0 && dest_age_secs < SII_ZIP_TTL_SECS {
                        up_to_date_cnt.fetch_add(1, Ordering::Relaxed);
                        got_zip = true;
                    }

                    if !got_zip {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let prev_entry = if !force && dest_size > 0 {
                            cache_m.lock().unwrap().get(&code).cloned()
                        } else {
                            None
                        };
                        match download_one_zip_conditional(
                            &agent,
                            &url,
                            &part,
                            &dest,
                            prev_entry.as_ref(),
                        ) {
                            Ok(DownloadOutcome::NotModified) => {
                                up_to_date_cnt.fetch_add(1, Ordering::Relaxed);
                                got_zip = true;
                            }
                            Ok(DownloadOutcome::Downloaded(mb, meta)) => {
                                downloaded_cnt.fetch_add(1, Ordering::Relaxed);
                                if let Some(hm) = meta {
                                    cache_m.lock().unwrap().insert(code.clone(), hm);
                                }
                                send_log(tx, format!("  {}: descargado ({mb:.2} MB)", cm.name));
                                got_zip = true;
                            }
                            Err(e) => {
                                if dest_size > 0 {
                                    up_to_date_cnt.fetch_add(1, Ordering::Relaxed);
                                    got_zip = true;
                                    send_log(tx, format!("  {}: conservando copia local ({e})", cm.name));
                                } else {
                                    error_cnt.fetch_add(1, Ordering::Relaxed);
                                    send_log(tx, format!("  {}: no disponible ({e})", cm.name));
                                }
                            }
                        }
                    }

                    if got_zip {
                        results_m.lock().unwrap()[idx] = Some(dest);
                    }
                    let done = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                    send_stage(
                        tx,
                        format!("Descargando comunas SII ({done}/{total}): {}", cm.name),
                        (done as f32) / (total as f32),
                    );
                }
            });
        }
    });

    let cache_final = cache_m.into_inner().unwrap();
    if let Ok(json) = serde_json::to_string_pretty(&cache_final) {
        let _ = fs::write(&cache_path, json);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }

    let downloaded = downloaded_cnt.load(Ordering::Relaxed);
    let up_to_date = up_to_date_cnt.load(Ordering::Relaxed);
    let errors = error_cnt.load(Ordering::Relaxed);
    send_log(
        tx,
        format!("Mapas comunales SII: {downloaded} descargado(s), {up_to_date} al día, {errors} con inconvenientes."),
    );

    let local_zips: Vec<PathBuf> = results_m
        .into_inner()
        .unwrap()
        .into_iter()
        .flatten()
        .collect();
    if local_zips.is_empty() {
        return Err("No se pudo descargar la cartografía comunal desde el SII.".into());
    }
    Ok(local_zips)
}

enum DownloadOutcome {
    NotModified,
    Downloaded(f64, Option<SiiCacheEntry>),
}

/// Descarga en un solo viaje HTTP (`GET` condicional con `If-None-Match` / `If-Modified-Since`)
/// eliminando el round-trip previo de `HEAD` y validando integridad ZIP antes de reemplazar.
fn download_one_zip_conditional(
    agent: &ureq::Agent,
    url: &str,
    part: &Path,
    dest: &Path,
    prev: Option<&SiiCacheEntry>,
) -> Result<DownloadOutcome, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        let res = (|| -> Result<DownloadOutcome, String> {
            let mut req = agent.get(url);
            if let Some(p) = prev {
                if !p.etag.is_empty() {
                    req = req.set("If-None-Match", &p.etag);
                } else if !p.last_modified.is_empty() {
                    req = req.set("If-Modified-Since", &p.last_modified);
                }
            }
            let resp = req.call().map_err(|e| format!("{e}"))?;
            if resp.status() == 304 {
                return Ok(DownloadOutcome::NotModified);
            }
            let meta = Some(SiiCacheEntry {
                etag: resp.header("ETag").unwrap_or("").to_owned(),
                last_modified: resp.header("Last-Modified").unwrap_or("").to_owned(),
                content_length: resp.header("Content-Length").unwrap_or("").to_owned(),
            });
            let mut reader = resp.into_reader();
            let mut out = File::create(part).map_err(|e| format!("{e}"))?;
            let mut buf = [0u8; 65536];
            let mut total = 0u64;
            loop {
                let n = reader.read(&mut buf).map_err(|e| format!("{e}"))?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| format!("{e}"))?;
                total += n as u64;
            }
            out.flush().map_err(|e| format!("{e}"))?;
            drop(out);

            // Validar integridad del archivo descargado antes de guardarlo
            {
                let f = File::open(part).map_err(|e| format!("{e}"))?;
                let mut z = ZipArchive::new(f).map_err(|e| format!("Archivo descargado incompleto: {e}"))?;
                if z.is_empty() {
                    return Err("Archivo descargado vacío".into());
                }
                for i in 0..z.len() {
                    let _ = z.by_index(i).map_err(|e| format!("Archivo descargado dañado: {e}"))?;
                }
            }
            if dest.exists() {
                let _ = fs::remove_file(dest);
            }
            fs::rename(part, dest).map_err(|e| format!("{e}"))?;
            Ok(DownloadOutcome::Downloaded(
                total as f64 / (1024.0 * 1024.0),
                meta,
            ))
        })();

        match res {
            Ok(out) => return Ok(out),
            Err(e) => {
                let _ = fs::remove_file(part);
                last_err = e;
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(800 * (attempt + 1)));
                }
            }
        }
    }
    Err(last_err)
}

#[derive(Default)]
struct Arena {
    buf: Vec<u8>,
    map: HashMap<String, (u32, u32)>,
}

impl Arena {
    fn add(&mut self, text: &str) -> (u32, u32) {
        if text.is_empty() {
            return (0, 0);
        }
        if let Some(&hit) = self.map.get(text) {
            return hit;
        }
        let off = self.buf.len() as u32;
        let bytes = text.as_bytes();
        let len = bytes.len() as u32;
        self.buf.extend_from_slice(bytes);
        self.map.insert(text.to_owned(), (off, len));
        (off, len)
    }
}

#[allow(dead_code)]
fn zips_signature(zips: &[PathBuf]) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut sorted = zips.to_vec();
    sorted.sort();
    let mut h = DefaultHasher::new();
    for z in sorted {
        let name = z.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let sz = fs::metadata(&z).map(|m| m.len()).unwrap_or(0);
        let mt = fs::metadata(&z)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        name.hash(&mut h);
        sz.hash(&mut h);
        mt.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

fn norm_id_str(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    if let Ok(v) = t.parse::<f64>() {
        if v.is_finite() {
            return format!("{}", v as i64);
        }
    }
    t.to_owned()
}

fn read_sql_str(row: &rusqlite::Row<'_>, idx: usize) -> String {
    use rusqlite::types::ValueRef;
    match row.get_ref(idx) {
        Ok(ValueRef::Text(b)) => String::from_utf8_lossy(b).into_owned(),
        Ok(ValueRef::Integer(v)) => v.to_string(),
        Ok(ValueRef::Real(v)) => {
            if v.fract() == 0.0 {
                format!("{}", v as i64)
            } else {
                v.to_string()
            }
        }
        _ => String::new(),
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn get_feature_table(conn: &Connection) -> Result<(String, i32, String), String> {
    let (table, srs_id) = conn
        .query_row(
            "SELECT table_name, srs_id FROM gpkg_contents WHERE data_type = 'features' LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?)),
        )
        .map_err(|_| "El archivo cartográfico de la comuna no contiene predios válidos.".to_owned())?;
    let geom_col = conn
        .query_row(
            "SELECT column_name FROM gpkg_geometry_columns WHERE table_name = ?1 LIMIT 1",
            [&table],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "geom".to_owned());
    Ok((table, srs_id, geom_col))
}

fn open_gpkg_fast(path: &Path) -> Result<Connection, rusqlite::Error> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    let _ = conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA mmap_size=268435456;");
    Ok(conn)
}

fn table_columns_map(conn: &Connection, table: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let sql = format!("PRAGMA table_info({})", quote_ident(table));
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                map.insert(col.to_ascii_uppercase(), col);
            }
        }
    }
    map
}

fn sql_col_expr(cols: &HashMap<String, String>, target_upper: &str) -> String {
    cols.get(target_upper)
        .map(|actual| quote_ident(actual))
        .unwrap_or_else(|| "NULL".to_owned())
}

fn area_ring_m2(coords: &[(f64, f64)]) -> f64 {
    if coords.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    let n = coords.len();
    for i in 0..n {
        let (x1, y1) = coords[i];
        let (x2, y2) = coords[(i + 1) % n];
        sum += x1 * y2 - x2 * y1;
    }
    sum.abs() * 0.5
}

/// Área geodésica en m² a partir de vértices proyectados en Web Mercator (`mx, my`),
/// corrigiendo la distorsión de escala `cos²(lat) = (2 / (e^(y/R) + e^(-y/R)))²`.
fn area_mercator_ring_m2(merc_coords: &[(f64, f64)]) -> f64 {
    if merc_coords.len() < 3 {
        return 0.0;
    }
    const EARTH_R: f64 = 6_378_137.0;
    let mut sum = 0.0;
    let mut sum_y = 0.0;
    let n = merc_coords.len();
    let (ox, oy) = merc_coords[0];
    for i in 0..n {
        let (x1, y1) = merc_coords[i];
        let (x2, y2) = merc_coords[(i + 1) % n];
        sum += (x1 - ox) * (y2 - oy) - (x2 - ox) * (y1 - oy);
        sum_y += y1;
    }
    let mean_y = sum_y / (n as f64);
    let e = (mean_y / EARTH_R).exp();
    let cos_lat = 2.0 / (e + 1.0 / e);
    (sum.abs() * 0.5) * (cos_lat * cos_lat)
}

#[inline]
fn is_non_utm_srs(srs_id: i32, first_pt: (f64, f64)) -> bool {
    matches!(srs_id, 4326 | 4674 | 4269 | 4170 | 3857 | 900913 | 102100)
        || (first_pt.0.abs() <= 180.0 && first_pt.1.abs() <= 90.0)
}

fn rd_u32_bo(buf: &[u8], pos: usize, le: bool) -> Result<u32, String> {
    let slice: [u8; 4] = buf
        .get(pos..pos + 4)
        .ok_or("WKB truncado")?
        .try_into()
        .map_err(|_| "WKB truncado")?;
    Ok(if le {
        u32::from_le_bytes(slice)
    } else {
        u32::from_be_bytes(slice)
    })
}

fn rd_f64_bo(buf: &[u8], pos: usize, le: bool) -> Result<f64, String> {
    let slice: [u8; 8] = buf
        .get(pos..pos + 8)
        .ok_or("WKB truncado")?
        .try_into()
        .map_err(|_| "WKB truncado")?;
    Ok(if le {
        f64::from_le_bytes(slice)
    } else {
        f64::from_be_bytes(slice)
    })
}

fn parse_wkb_polygon(buf: &[u8], mut pos: usize) -> Result<(Vec<Vec<(f64, f64)>>, usize), String> {
    let le = *buf.get(pos).ok_or("WKB truncado")? == 1;
    pos += 1;
    let gtype = rd_u32_bo(buf, pos, le)?;
    pos += 4;
    if gtype != 3 {
        return Err(format!("Subgeometría WKB no soportada: {gtype}"));
    }
    let n_rings = rd_u32_bo(buf, pos, le)? as usize;
    pos += 4;
    let mut rings = Vec::with_capacity(n_rings);
    for _ in 0..n_rings {
        let n_pts = rd_u32_bo(buf, pos, le)? as usize;
        pos += 4;
        let mut pts = Vec::with_capacity(n_pts);
        for _ in 0..n_pts {
            let x = rd_f64_bo(buf, pos, le)?;
            let y = rd_f64_bo(buf, pos + 8, le)?;
            pos += 16;
            pts.push((x, y));
        }
        rings.push(pts);
    }
    Ok((rings, pos))
}

fn parse_gpkg_polygons(blob: &[u8]) -> Result<Vec<Vec<Vec<(f64, f64)>>>, String> {
    if blob.len() < 8 || &blob[0..2] != b"GP" {
        return Err("Blob GeoPackage inválido".into());
    }
    let flags = blob[3];
    if (flags >> 4) & 1 == 1 {
        return Ok(Vec::new());
    }
    let env_size = match (flags >> 1) & 0x07 {
        0 => 0,
        1 => 32,
        2 | 3 => 48,
        4 => 64,
        _ => 0,
    };
    let offset = 8 + env_size;
    if offset + 5 > blob.len() {
        return Ok(Vec::new());
    }
    let le = blob[offset] == 1;
    let gtype = rd_u32_bo(blob, offset + 1, le)?;
    match gtype {
        3 => {
            let (rings, _) = parse_wkb_polygon(blob, offset)?;
            Ok(vec![rings])
        }
        6 => {
            let n_polys = rd_u32_bo(blob, offset + 5, le)? as usize;
            let mut pos = offset + 9;
            let mut polys = Vec::with_capacity(n_polys);
            for _ in 0..n_polys {
                let (rings, next_pos) = parse_wkb_polygon(blob, pos)?;
                polys.push(rings);
                pos = next_pos;
            }
            Ok(polys)
        }
        _ => Ok(Vec::new()),
    }
}

#[derive(Clone, Copy)]
pub struct RawProp {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
    pub area_m2: f32,
    #[allow(dead_code)]
    pub comuna_idx: u16,
    pub destino: u16,
    pub manzana: u32,
    pub predio: u32,
    pub poly_start: u32,
    pub poly_count: u32,
    pub d_off: u32,
    pub d_len: u32,
    pub bc_off: u32,
    pub bc_len: u32,
    pub avaluo: u64,
    pub semestre: u16,
    pub agno: u16,
}

#[derive(Clone)]
pub struct ComunaParsed {
    pub comuna_name: String,
    pub comuna_code: u32,
    pub srs_id: i32,
    pub origin_mx: f64,
    pub origin_my: f64,
    pub props: Vec<RawProp>,
    pub polys: Vec<(u32, u32)>,
    pub rings: Vec<(u32, u32)>,
    pub verts_rel: Vec<[f32; 2]>, // 8 bytes/vértice relativos a (origin_mx, origin_my) -> 50% menos disco y RAM
    pub arena: Vec<u8>,
}

pub(crate) fn file_sig(path: &Path) -> (u64, u64) {
    let meta = fs::metadata(path).ok();
    let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mt = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (sz, mt)
}

fn rd_u16_le(b: &[u8], off: &mut usize) -> Result<u16, String> {
    let s: [u8; 2] = b.get(*off..*off + 2).ok_or("rc1 truncado")?.try_into().unwrap();
    *off += 2;
    Ok(u16::from_le_bytes(s))
}

fn rd_u32_le(b: &[u8], off: &mut usize) -> Result<u32, String> {
    let s: [u8; 4] = b.get(*off..*off + 4).ok_or("rc1 truncado")?.try_into().unwrap();
    *off += 4;
    Ok(u32::from_le_bytes(s))
}

fn rd_i32_le(b: &[u8], off: &mut usize) -> Result<i32, String> {
    let s: [u8; 4] = b.get(*off..*off + 4).ok_or("rc1 truncado")?.try_into().unwrap();
    *off += 4;
    Ok(i32::from_le_bytes(s))
}

fn rd_u64_le(b: &[u8], off: &mut usize) -> Result<u64, String> {
    let s: [u8; 8] = b.get(*off..*off + 8).ok_or("rc1 truncado")?.try_into().unwrap();
    *off += 8;
    Ok(u64::from_le_bytes(s))
}

fn rd_f32_le(b: &[u8], off: &mut usize) -> Result<f32, String> {
    let s: [u8; 4] = b.get(*off..*off + 4).ok_or("rc1 truncado")?.try_into().unwrap();
    *off += 4;
    Ok(f32::from_le_bytes(s))
}

fn rd_f64_le(b: &[u8], off: &mut usize) -> Result<f64, String> {
    let s: [u8; 8] = b.get(*off..*off + 8).ok_or("rc1 truncado")?.try_into().unwrap();
    *off += 8;
    Ok(f64::from_le_bytes(s))
}

fn save_rc1(path: &Path, zip_size: u64, zip_mtime: u64, cp: &ComunaParsed) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("rc2.tmp");
    let mut w = BufWriter::with_capacity(256 * 1024, File::create(&tmp).map_err(|e| format!("{e}"))?);
    let name_b = cp.comuna_name.as_bytes();
    w.write_all(RC2_MAGIC).map_err(|e| format!("{e}"))?;
    w.write_all(&2u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&zip_size.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&zip_mtime.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cp.comuna_code.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cp.srs_id.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cp.origin_mx.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cp.origin_my.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(name_b.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cp.props.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cp.polys.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cp.rings.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cp.verts_rel.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cp.arena.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(name_b).map_err(|e| format!("{e}"))?;
    for p in &cp.props {
        w.write_all(&((p.min_x - cp.origin_mx) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&((p.min_y - cp.origin_my) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&((p.max_x - cp.origin_mx) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&((p.max_y - cp.origin_my) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.area_m2.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.destino.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.semestre.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.agno.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.manzana.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.predio.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.poly_start.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.poly_count.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.d_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.d_len.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.bc_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.bc_len.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&p.avaluo.to_le_bytes()).map_err(|e| format!("{e}"))?;
    }
    for &(a, b) in &cp.polys {
        w.write_all(&a.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&b.to_le_bytes()).map_err(|e| format!("{e}"))?;
    }
    for &(a, b) in &cp.rings {
        w.write_all(&a.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&b.to_le_bytes()).map_err(|e| format!("{e}"))?;
    }
    for &[vx, vy] in &cp.verts_rel {
        w.write_all(&vx.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&vy.to_le_bytes()).map_err(|e| format!("{e}"))?;
    }
    w.write_all(&cp.arena).map_err(|e| format!("{e}"))?;
    w.flush().map_err(|e| format!("{e}"))?;
    drop(w);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| format!("{e}"))?;
    Ok(())
}

pub fn save_rc2(path: &Path, zip_size: u64, zip_mtime: u64, cp: &ComunaParsed) -> Result<(), String> {
    save_rc1(path, zip_size, zip_mtime, cp)
}

/// Lee solo la cabecera de un `roles.rc2` sin cargar vértices ni arena de strings.
pub fn read_rc2_header(path: &Path) -> Option<(u64, u64, u32, String, u32)> {
    let mut f = File::open(path).ok()?;
    let mut hdr = [0u8; 76];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != RC2_MAGIC {
        return None;
    }
    let mut off = 8usize;
    let ver = rd_u32_le(&hdr, &mut off).ok()?;
    if ver != 2 {
        return None;
    }
    let sz = rd_u64_le(&hdr, &mut off).ok()?;
    let mt = rd_u64_le(&hdr, &mut off).ok()?;
    let comuna_code = rd_u32_le(&hdr, &mut off).ok()?;
    let _srs_id = rd_i32_le(&hdr, &mut off).ok()?;
    let _origin_mx = rd_f64_le(&hdr, &mut off).ok()?;
    let _origin_my = rd_f64_le(&hdr, &mut off).ok()?;
    let name_len = rd_u32_le(&hdr, &mut off).ok()? as usize;
    let n_props = rd_u32_le(&hdr, &mut off).ok()?;
    if name_len > 256 || n_props == 0 {
        return None;
    }
    let mut nb = vec![0u8; name_len];
    f.read_exact(&mut nb).ok()?;
    let name = String::from_utf8(nb).ok()?;
    Some((sz, mt, comuna_code, name, n_props))
}

/// Lee solo los metadatos de predios (`manzana`, `predio`, `area_m2`, dirección) de un `roles.rc2`,
/// **saltando** `polys`, `rings` y `verts_rel` (ahorra >90 % de lectura de disco y RAM en Catastro).
pub fn load_rc2_props_only(path: &Path) -> Option<(u32, Vec<(u32, u32, f32, String)>)> {
    use std::io::Seek;
    let mut f = File::open(path).ok()?;
    let mut hdr = [0u8; 76];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != RC2_MAGIC {
        return None;
    }
    let mut off = 8usize;
    let ver = rd_u32_le(&hdr, &mut off).ok()?;
    if ver != 2 {
        return None;
    }
    let _sz = rd_u64_le(&hdr, &mut off).ok()?;
    let _mt = rd_u64_le(&hdr, &mut off).ok()?;
    let comuna_code = rd_u32_le(&hdr, &mut off).ok()?;
    let _srs_id = rd_i32_le(&hdr, &mut off).ok()?;
    let _origin_mx = rd_f64_le(&hdr, &mut off).ok()?;
    let _origin_my = rd_f64_le(&hdr, &mut off).ok()?;
    let name_len = rd_u32_le(&hdr, &mut off).ok()? as usize;
    let n_props = rd_u32_le(&hdr, &mut off).ok()? as usize;
    let n_polys = rd_u32_le(&hdr, &mut off).ok()? as usize;
    let n_rings = rd_u32_le(&hdr, &mut off).ok()? as usize;
    let n_verts = rd_u32_le(&hdr, &mut off).ok()? as usize;
    let arena_len = rd_u32_le(&hdr, &mut off).ok()? as usize;
    if name_len > 256 || n_props == 0 {
        return None;
    }
    // Saltar nombre de comuna y leer tabla de props (66 bytes/predio) de una sola vez
    f.seek(std::io::SeekFrom::Current(name_len as i64)).ok()?;
    const PROP_REC_BYTES: usize = 66;
    let mut props_raw = vec![0u8; n_props.checked_mul(PROP_REC_BYTES)?];
    f.read_exact(&mut props_raw).ok()?;
    // Saltar geometría completa (`polys`, `rings`, `verts_rel`) directo hacia `arena`
    let geom_skip = (n_polys as u64)
        .checked_mul(8)?
        .checked_add((n_rings as u64).checked_mul(8)?)?
        .checked_add((n_verts as u64).checked_mul(8)?)?;
    f.seek(std::io::SeekFrom::Current(geom_skip as i64)).ok()?;
    let mut arena = vec![0u8; arena_len];
    if arena_len > 0 {
        f.read_exact(&mut arena).ok()?;
    }

    let mut out = Vec::with_capacity(n_props);
    for i in 0..n_props {
        let base = i * PROP_REC_BYTES;
        let area_m2 = f32::from_le_bytes(props_raw[base + 16..base + 20].try_into().ok()?);
        let manzana = u32::from_le_bytes(props_raw[base + 26..base + 30].try_into().ok()?);
        let predio = u32::from_le_bytes(props_raw[base + 30..base + 34].try_into().ok()?);
        let d_off = u32::from_le_bytes(props_raw[base + 42..base + 46].try_into().ok()?) as usize;
        let d_len = u32::from_le_bytes(props_raw[base + 46..base + 50].try_into().ok()?) as usize;
        let dir = if d_len > 0 {
            arena
                .get(d_off..d_off.saturating_add(d_len))
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("Sin dato")
                .to_owned()
        } else {
            "Sin dato".to_owned()
        };
        out.push((manzana, predio, area_m2, dir));
    }
    Some((comuna_code, out))
}

pub fn load_rc2_unverified(path: &Path) -> Option<ComunaParsed> {
    load_rc1_inner(path, None)
}

#[allow(dead_code)]
fn load_rc1(path: &Path, expected_size: u64, expected_mtime: u64) -> Option<ComunaParsed> {
    load_rc1_inner(path, Some((expected_size, expected_mtime)))
}

fn load_rc1_inner(path: &Path, expected: Option<(u64, u64)>) -> Option<ComunaParsed> {
    let b = fs::read(path).ok()?;
    if b.len() < 76 || &b[0..8] != RC2_MAGIC {
        return None;
    }
    let mut off = 8usize;
    let ver = rd_u32_le(&b, &mut off).ok()?;
    if ver != 2 {
        return None;
    }
    let sz = rd_u64_le(&b, &mut off).ok()?;
    let mt = rd_u64_le(&b, &mut off).ok()?;
    if let Some((es, em)) = expected {
        if sz != es || mt != em {
            return None;
        }
    }
    let comuna_code = rd_u32_le(&b, &mut off).ok()?;
    let srs_id = rd_i32_le(&b, &mut off).ok()?;
    let origin_mx = rd_f64_le(&b, &mut off).ok()?;
    let origin_my = rd_f64_le(&b, &mut off).ok()?;
    let name_len = rd_u32_le(&b, &mut off).ok()? as usize;
    let n_props = rd_u32_le(&b, &mut off).ok()? as usize;
    let n_polys = rd_u32_le(&b, &mut off).ok()? as usize;
    let n_rings = rd_u32_le(&b, &mut off).ok()? as usize;
    let n_verts = rd_u32_le(&b, &mut off).ok()? as usize;
    let arena_len = rd_u32_le(&b, &mut off).ok()? as usize;

    let name_end = off.checked_add(name_len)?;
    let comuna_name = std::str::from_utf8(b.get(off..name_end)?).ok()?.to_owned();
    off = name_end;

    let mut props = Vec::with_capacity(n_props);
    for _ in 0..n_props {
        let min_x = rd_f32_le(&b, &mut off).ok()? as f64 + origin_mx;
        let min_y = rd_f32_le(&b, &mut off).ok()? as f64 + origin_my;
        let max_x = rd_f32_le(&b, &mut off).ok()? as f64 + origin_mx;
        let max_y = rd_f32_le(&b, &mut off).ok()? as f64 + origin_my;
        let area_m2 = rd_f32_le(&b, &mut off).ok()?;
        let destino = rd_u16_le(&b, &mut off).ok()?;
        let semestre = rd_u16_le(&b, &mut off).ok()?;
        let agno = rd_u16_le(&b, &mut off).ok()?;
        let manzana = rd_u32_le(&b, &mut off).ok()?;
        let predio = rd_u32_le(&b, &mut off).ok()?;
        let poly_start = rd_u32_le(&b, &mut off).ok()?;
        let poly_count = rd_u32_le(&b, &mut off).ok()?;
        let d_off = rd_u32_le(&b, &mut off).ok()?;
        let d_len = rd_u32_le(&b, &mut off).ok()?;
        let bc_off = rd_u32_le(&b, &mut off).ok()?;
        let bc_len = rd_u32_le(&b, &mut off).ok()?;
        let avaluo = rd_u64_le(&b, &mut off).ok()?;
        props.push(RawProp {
            min_x, min_y, max_x, max_y, area_m2, comuna_idx: 0, destino,
            manzana, predio, poly_start, poly_count, d_off, d_len, bc_off, bc_len,
            avaluo, semestre, agno,
        });
    }
    let mut polys = Vec::with_capacity(n_polys);
    for _ in 0..n_polys {
        polys.push((rd_u32_le(&b, &mut off).ok()?, rd_u32_le(&b, &mut off).ok()?));
    }
    let mut rings = Vec::with_capacity(n_rings);
    for _ in 0..n_rings {
        rings.push((rd_u32_le(&b, &mut off).ok()?, rd_u32_le(&b, &mut off).ok()?));
    }
    let mut verts_rel = Vec::with_capacity(n_verts);
    for _ in 0..n_verts {
        verts_rel.push([rd_f32_le(&b, &mut off).ok()?, rd_f32_le(&b, &mut off).ok()?]);
    }
    let arena = b.get(off..off.checked_add(arena_len)?)?.to_vec();
    Some(ComunaParsed {
        comuna_name,
        comuna_code,
        srs_id,
        origin_mx,
        origin_my,
        props,
        polys,
        rings,
        verts_rel,
        arena,
    })
}

fn parse_one_zip(zip_path: &Path, tmp_dir: &Path) -> Result<Option<ComunaParsed>, String> {
    let zname = zip_path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let f = File::open(zip_path).map_err(|e| format!("No se pudo abrir {zname}: {e}"))?;
    let mut archive = ZipArchive::new(f).map_err(|_| format!("El archivo descargado ({zname}) está incompleto o dañado."))?;
    let mut poli_entries = Vec::new();
    let mut pts_entries = Vec::new();
    for i in 0..archive.len() {
        let name = archive.by_index(i).map_err(|e| format!("{e}"))?.name().to_owned();
        let up = name.to_ascii_uppercase();
        if up.ends_with("_POLIGONOS.GPKG") {
            poli_entries.push(name);
        } else if up.ends_with("_PUNTOS.GPKG") {
            pts_entries.push(name);
        }
    }
    if poli_entries.is_empty() {
        return Ok(None);
    }

    // 1. Atributos desde *_PUNTOS.gpkg
    let mut attrs: HashMap<(String, String, String), (String, u64, String)> = HashMap::new();
    for p_entry in pts_entries {
        let out_p = tmp_dir.join("pts.gpkg");
        {
            let mut zf = archive.by_name(&p_entry).map_err(|e| format!("{e}"))?;
            let mut wf = File::create(&out_p).map_err(|e| format!("{e}"))?;
            std::io::copy(&mut zf, &mut wf).map_err(|e| format!("{e}"))?;
        }
        if let Ok(conn) = open_gpkg_fast(&out_p) {
            if let Ok((table, _, _)) = get_feature_table(&conn) {
                let cols = table_columns_map(&conn, &table);
                if cols.contains_key("COMUNA") && cols.contains_key("MANZANA") && cols.contains_key("PREDIO") {
                    let sql = format!(
                        "SELECT {}, {}, {}, {}, {}, {}, {}, {} FROM {}",
                        sql_col_expr(&cols, "COMUNA"),
                        sql_col_expr(&cols, "MANZANA"),
                        sql_col_expr(&cols, "PREDIO"),
                        sql_col_expr(&cols, "DIRECCION_PREDIAL"),
                        sql_col_expr(&cols, "AVALUO_TOTAL"),
                        sql_col_expr(&cols, "COMUNA_BC"),
                        sql_col_expr(&cols, "MANZANA_BC"),
                        sql_col_expr(&cols, "PREDIO_BC"),
                        quote_ident(&table)
                    );
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        let _ = stmt.query_map([], |r| {
                            let com = norm_id_str(&read_sql_str(r, 0));
                            let man = norm_id_str(&read_sql_str(r, 1));
                            let pred = norm_id_str(&read_sql_str(r, 2));
                            let key = (com, man, pred);
                            if !attrs.contains_key(&key) {
                                let dir = read_sql_str(r, 3).trim().to_owned();
                                let av_s = read_sql_str(r, 4);
                                let av = av_s.trim().parse::<f64>().ok().filter(|v| *v > 0.0).unwrap_or(0.0) as u64;
                                let cbc = norm_id_str(&read_sql_str(r, 5));
                                let mbc = norm_id_str(&read_sql_str(r, 6));
                                let pbc = norm_id_str(&read_sql_str(r, 7));
                                let bc = if !cbc.is_empty() && !mbc.is_empty() && !pbc.is_empty() {
                                    format!("{cbc}-{mbc}-{pbc}")
                                } else {
                                    String::new()
                                };
                                attrs.insert(key, (dir, av, bc));
                            }
                            Ok(())
                        }).and_then(|iter| {
                            for _ in iter {}
                            Ok(())
                        });
                    }
                }
            }
        }
        let _ = fs::remove_file(&out_p);
    }

    // 2. Geometrías desde *_POLIGONOS.gpkg
    let mut arena = Arena::default();
    let mut props: Vec<RawProp> = Vec::new();
    let mut polys: Vec<(u32, u32)> = Vec::new();
    let mut rings: Vec<(u32, u32)> = Vec::new();
    let mut verts_abs: Vec<(f64, f64)> = Vec::new();
    let mut comuna_name = zname.clone();
    let mut comuna_code = 0u32;
    let mut last_srs = 0i32;

    for g_entry in poli_entries {
        let out_p = tmp_dir.join("poly.gpkg");
        {
            let mut zf = archive.by_name(&g_entry).map_err(|e| format!("{e}"))?;
            let mut wf = File::create(&out_p).map_err(|e| format!("{e}"))?;
            std::io::copy(&mut zf, &mut wf).map_err(|e| format!("{e}"))?;
        }
        let conn = open_gpkg_fast(&out_p)
            .map_err(|e| format!("No se pudo leer la cartografía de {g_entry}: {e}"))?;
        let (table, srs_id, geom_col) = get_feature_table(&conn)?;
        last_srs = srs_id;
        let cols = table_columns_map(&conn, &table);
        let man_expr = sql_col_expr(&cols, "MANZANA");
        let pred_expr = sql_col_expr(&cols, "PREDIO");
        let g_expr = quote_ident(&geom_col);
        // Lectura secuencial sin ORDER BY en disco (evita ordenar decenas de MB de geometrías temporales);
        // ordenamos `props` en memoria en < 0,5 ms al terminar.
        let sql = format!(
            "SELECT {}, {}, {}, {}, {}, {}, {}, {} FROM {} WHERE {} IS NOT NULL",
            sql_col_expr(&cols, "NOM_COMUNA"),
            sql_col_expr(&cols, "COMUNA"),
            man_expr,
            pred_expr,
            sql_col_expr(&cols, "CODIGO_DESTINO"),
            sql_col_expr(&cols, "SEMESTRE"),
            sql_col_expr(&cols, "AGNO"),
            g_expr,
            quote_ident(&table),
            g_expr,
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("Error leyendo atributos comunales: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("Error consultando predios comunales: {e}"))?;

        let mut got_meta = false;
        while let Some(r) = rows.next().map_err(|e| format!("{e}"))? {
            let blob = match r.get_ref(7) {
                Ok(rusqlite::types::ValueRef::Blob(b)) => b,
                _ => continue,
            };
            let geoms = match parse_gpkg_polygons(blob) {
                Ok(g) if !g.is_empty() => g,
                _ => continue,
            };
            let c_name = read_sql_str(r, 0).trim().to_owned();
            let com_n = norm_id_str(&read_sql_str(r, 1));
            let man_n = norm_id_str(&read_sql_str(r, 2));
            let pred_n = norm_id_str(&read_sql_str(r, 3));
            let dest_s = read_sql_str(r, 4);
            let sem_i = norm_id_str(&read_sql_str(r, 5)).parse::<u16>().unwrap_or(0);
            let agno_i = norm_id_str(&read_sql_str(r, 6)).parse::<u16>().unwrap_or(0);

            if !got_meta {
                comuna_code = com_n.parse::<u32>().unwrap_or(0);
                if !c_name.is_empty() {
                    comuna_name = c_name;
                }
                got_meta = true;
            }

            let poly_start = polys.len() as u32;
            let mut poly_count = 0u32;
            let mut area_total = 0.0_f64;
            let mut p_min_x = f64::INFINITY;
            let mut p_max_x = f64::NEG_INFINITY;
            let mut p_min_y = f64::INFINITY;
            let mut p_max_y = f64::NEG_INFINITY;

            for anillos in geoms {
                if anillos.is_empty() || anillos[0].len() < 3 {
                    continue;
                }
                let use_merc_area = is_non_utm_srs(srs_id, anillos[0][0]);
                if !use_merc_area {
                    area_total += area_ring_m2(&anillos[0]);
                    for hole in &anillos[1..] {
                        area_total -= area_ring_m2(hole);
                    }
                }
                let ring_start = rings.len() as u32;
                let mut ring_count = 0u32;
                for (ring_idx, anillo) in anillos.into_iter().enumerate() {
                    let end = if anillo.len() > 1 && anillo[0] == anillo[anillo.len() - 1] {
                        anillo.len() - 1
                    } else {
                        anillo.len()
                    };
                    if end < 3 {
                        continue;
                    }
                    let v_start = verts_abs.len() as u32;
                    for &(x, y) in &anillo[..end] {
                        let (lon, lat) = source_to_lonlat(x, y, srs_id)?;
                        let (mx, my) = lonlat_to_mercator(lon, lat);
                        p_min_x = p_min_x.min(mx);
                        p_max_x = p_max_x.max(mx);
                        p_min_y = p_min_y.min(my);
                        p_max_y = p_max_y.max(my);
                        verts_abs.push((mx, my));
                    }
                    if use_merc_area {
                        let r_area = area_mercator_ring_m2(&verts_abs[v_start as usize..]);
                        if ring_idx == 0 {
                            area_total += r_area;
                        } else {
                            area_total -= r_area;
                        }
                    }
                    rings.push((v_start, end as u32));
                    ring_count += 1;
                }
                if ring_count > 0 {
                    polys.push((ring_start, ring_count));
                    poly_count += 1;
                }
            }
            if poly_count == 0 {
                continue;
            }
            let (dir_s, av, bc_s) = attrs
                .get(&(com_n, man_n.clone(), pred_n.clone()))
                .cloned()
                .unwrap_or_default();
            let (d_off, d_len) = arena.add(&dir_s);
            let (bc_off, bc_len) = arena.add(&bc_s);
            let dest_u16 = dest_s.trim().bytes().next().unwrap_or(0) as u16;
            props.push(RawProp {
                min_x: p_min_x,
                min_y: p_min_y,
                max_x: p_max_x,
                max_y: p_max_y,
                area_m2: area_total.max(0.0) as f32,
                comuna_idx: 0,
                destino: dest_u16,
                manzana: man_n.parse::<u32>().unwrap_or(0),
                predio: pred_n.parse::<u32>().unwrap_or(0),
                poly_start,
                poly_count,
                d_off,
                d_len,
                bc_off,
                bc_len,
                avaluo: av,
                semestre: sem_i,
                agno: agno_i,
            });
        }
        drop(rows);
        drop(stmt);
        drop(conn);
        let _ = fs::remove_file(&out_p);
    }

    if props.is_empty() {
        return Ok(None);
    }
    props.sort_by_key(|p| (p.manzana, p.predio));
    let mut c_min_x = f64::INFINITY;
    let mut c_max_x = f64::NEG_INFINITY;
    let mut c_min_y = f64::INFINITY;
    let mut c_max_y = f64::NEG_INFINITY;
    for p in &props {
        c_min_x = c_min_x.min(p.min_x);
        c_max_x = c_max_x.max(p.max_x);
        c_min_y = c_min_y.min(p.min_y);
        c_max_y = c_max_y.max(p.max_y);
    }
    let origin_mx = 0.5 * (c_min_x + c_max_x);
    let origin_my = 0.5 * (c_min_y + c_max_y);
    let verts_rel: Vec<[f32; 2]> = verts_abs
        .into_iter()
        .map(|(vx, vy)| [(vx - origin_mx) as f32, (vy - origin_my) as f32])
        .collect();
    Ok(Some(ComunaParsed {
        comuna_name,
        comuna_code,
        srs_id: last_srs,
        origin_mx,
        origin_my,
        props,
        polys,
        rings,
        verts_rel,
        arena: arena.buf,
    }))
}

/// Construye `roles.bin` (`ROLESBN1`) desde los ZIPs locales en Rust puro,
/// reutilizando el caché `.rc1` por comuna y parseando en paralelo solo las comunas nuevas.
#[allow(dead_code)]
pub fn build_roles_bin(
    zips: &[PathBuf],
    output_file: &Path,
    cache_dir: &Path,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    if zips.is_empty() {
        return Err("Sin ZIPs cartográficos para construir roles.bin".into());
    }

    let sig = zips_signature(zips);
    let manifest_p = output_file.parent().unwrap_or(Path::new(".")).join(".roles_manifest.json");
    if !force && output_file.exists() {
        if let Ok(raw) = fs::read_to_string(&manifest_p) {
            if let Ok(mf) = serde_json::from_str::<RolesManifest>(&raw) {
                let cur_sz = fs::metadata(output_file).map(|m| m.len()).unwrap_or(0);
                if mf.sig == sig && mf.size == cur_sz {
                    send_log(tx, "roles.bin ya está al día (caché exacto).");
                    return Ok(false);
                }
            }
        }
    }

    let _ = fs::create_dir_all(cache_dir);
    let total = zips.len();
    let parsed_slots: Mutex<Vec<Option<ComunaParsed>>> = Mutex::new(vec![None; total]);
    let next_idx = AtomicUsize::new(0);
    let done_cnt = AtomicUsize::new(0);
    let cached_cnt = AtomicUsize::new(0);
    let parsed_cnt = AtomicUsize::new(0);
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(4)
        .min(total);

    std::thread::scope(|scope| {
        for wi in 0..workers {
            let next_idx = &next_idx;
            let done_cnt = &done_cnt;
            let cached_cnt = &cached_cnt;
            let parsed_cnt = &parsed_cnt;
            let parsed_slots = &parsed_slots;
            let first_err = &first_err;
            scope.spawn(move || {
                let tmp_dir = std::env::temp_dir()
                    .join(format!("visor_roles_build_{}_{wi}", std::process::id()));
                let _ = fs::remove_dir_all(&tmp_dir);
                let _ = fs::create_dir_all(&tmp_dir);

                loop {
                    if cancel.load(Ordering::Relaxed) || first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let zi = next_idx.fetch_add(1, Ordering::Relaxed);
                    if zi >= total {
                        break;
                    }
                    let zip_path = &zips[zi];
                    let stem = zip_path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let rc1_path = cache_dir.join(format!("{stem}.rc1"));
                    let (zsz, zmt) = file_sig(zip_path);

                    let maybe_cp = if !force {
                        load_rc1(&rc1_path, zsz, zmt)
                    } else {
                        None
                    };

                    let cp_res = if let Some(cp) = maybe_cp {
                        cached_cnt.fetch_add(1, Ordering::Relaxed);
                        Ok(Some(cp))
                    } else {
                        match parse_one_zip(zip_path, &tmp_dir) {
                            Ok(Some(cp)) => {
                                let _ = save_rc1(&rc1_path, zsz, zmt, &cp);
                                parsed_cnt.fetch_add(1, Ordering::Relaxed);
                                send_log(
                                    tx,
                                    format!(
                                        "  -> {}: {} predios listos",
                                        cp.comuna_name,
                                        cp.props.len(),
                                    ),
                                );
                                Ok(Some(cp))
                            }
                            Ok(None) => Ok(None),
                            Err(e) => Err(e),
                        }
                    };

                    match cp_res {
                        Ok(opt) => {
                            parsed_slots.lock().unwrap()[zi] = opt;
                        }
                        Err(e) => {
                            let mut guard = first_err.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(e);
                            }
                            break;
                        }
                    }

                    let done = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                    send_stage(
                        tx,
                        format!("Construyendo mapa ({done}/{total}): {stem}"),
                        done as f32 / total as f32,
                    );
                }
                let _ = fs::remove_dir_all(&tmp_dir);
            });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }

    send_log(
        tx,
        format!(
            "SII caché: {} comuna(s) desde caché, {} nueva(s)/reprocesada(s).",
            cached_cnt.load(Ordering::Relaxed),
            parsed_cnt.load(Ordering::Relaxed)
        ),
    );

    // Ensamblar roles.bin final desde los ComunaParsed
    let loaded_comunas: Vec<ComunaParsed> = parsed_slots.into_inner().unwrap().into_iter().flatten().collect();
    let mut g_min_x = f64::INFINITY;
    let mut g_max_x = f64::NEG_INFINITY;
    let mut g_min_y = f64::INFINITY;
    let mut g_max_y = f64::NEG_INFINITY;
    let mut total_props = 0usize;
    let mut total_polys = 0usize;
    let mut total_rings = 0usize;
    let mut total_verts = 0usize;
    for cp in &loaded_comunas {
        total_props += cp.props.len();
        total_polys += cp.polys.len();
        total_rings += cp.rings.len();
        total_verts += cp.verts_rel.len();
        for p in &cp.props {
            g_min_x = g_min_x.min(p.min_x);
            g_max_x = g_max_x.max(p.max_x);
            g_min_y = g_min_y.min(p.min_y);
            g_max_y = g_max_y.max(p.max_y);
        }
    }
    if total_props == 0 {
        return Err("No se encontraron polígonos válidos en los ZIPs del SII.".into());
    }
    let origin_mx = 0.5 * (g_min_x + g_max_x);
    let origin_my = 0.5 * (g_min_y + g_max_y);

    let mut arena = Arena::default();
    let mut comunas: Vec<(u32, u32, u32)> = Vec::with_capacity(loaded_comunas.len());
    let mut props: Vec<RawProp> = Vec::with_capacity(total_props);
    let mut polys: Vec<(u32, u32)> = Vec::with_capacity(total_polys);
    let mut rings: Vec<(u32, u32)> = Vec::with_capacity(total_rings);
    let mut verts_out: Vec<[f32; 2]> = Vec::with_capacity(total_verts);

    for cp in loaded_comunas {
        let c_idx = comunas.len() as u16;
        let (co, cl) = arena.add(&cp.comuna_name);
        comunas.push((co, cl, cp.comuna_code));

        let v_base = verts_out.len() as u32;
        let r_base = rings.len() as u32;
        let p_base = polys.len() as u32;
        let dx = cp.origin_mx - origin_mx;
        let dy = cp.origin_my - origin_my;

        for [vx, vy] in cp.verts_rel {
            verts_out.push([(vx as f64 + dx) as f32, (vy as f64 + dy) as f32]);
        }
        for (vs, vc) in cp.polys {
            polys.push((vs + r_base, vc));
        }
        for (vs, vc) in cp.rings {
            rings.push((vs + v_base, vc));
        }

        let mut str_remap: HashMap<(u32, u32), (u32, u32)> = HashMap::new();
        let mut remap_str = |off: u32, len: u32| -> (u32, u32) {
            if len == 0 {
                return (0, 0);
            }
            if let Some(&h) = str_remap.get(&(off, len)) {
                return h;
            }
            let s = cp
                .arena
                .get(off as usize..(off + len) as usize)
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("");
            let res = arena.add(s);
            str_remap.insert((off, len), res);
            res
        };

        for mut p in cp.props {
            let (do_, dl) = remap_str(p.d_off, p.d_len);
            let (bo, bl) = remap_str(p.bc_off, p.bc_len);
            p.comuna_idx = c_idx;
            p.poly_start += p_base;
            p.d_off = do_;
            p.d_len = dl;
            p.bc_off = bo;
            p.bc_len = bl;
            props.push(p);
        }
    }

    if let Some(parent) = output_file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{e}"))?;
    }
    let tmp_out = output_file.with_extension("bin.tmp");
    {
        let mut w = BufWriter::with_capacity(
            1 << 20,
            File::create(&tmp_out).map_err(|e| format!("{e}"))?,
        );
        // Header 64 bytes
        w.write_all(b"ROLESBN1").map_err(|e| format!("{e}"))?;
        w.write_all(&1u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(comunas.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(props.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(polys.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(rings.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(verts_out.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(arena.buf.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&origin_mx.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&origin_my.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&[0u8; 12]).map_err(|e| format!("{e}"))?;

        for (co, cl, cc) in &comunas {
            w.write_all(&co.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&cl.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&cc.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        for p in &props {
            w.write_all(&((p.min_x - origin_mx) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&((p.min_y - origin_my) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&((p.max_x - origin_mx) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&((p.max_y - origin_my) as f32).to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.area_m2.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.comuna_idx.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.destino.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.manzana.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.predio.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.poly_start.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.poly_count.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.d_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.d_len.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.bc_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.bc_len.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.avaluo.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.semestre.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&p.agno.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&0u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        for (a, b) in &polys {
            w.write_all(&a.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&b.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        for (a, b) in &rings {
            w.write_all(&a.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&b.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        for &[vx, vy] in &verts_out {
            w.write_all(&vx.to_le_bytes()).map_err(|e| format!("{e}"))?;
            w.write_all(&vy.to_le_bytes()).map_err(|e| format!("{e}"))?;
        }
        w.write_all(&arena.buf).map_err(|e| format!("{e}"))?;
        w.flush().map_err(|e| format!("{e}"))?;
    }

    if output_file.exists() {
        let _ = fs::remove_file(output_file);
    }
    fs::rename(&tmp_out, output_file).map_err(|e| format!("{e}"))?;
    let sz = fs::metadata(output_file).map(|m| m.len()).unwrap_or(0);
    if let Ok(j) = serde_json::to_string_pretty(&RolesManifest { sig, size: sz }) {
        let _ = fs::write(&manifest_p, j);
    }
    send_log(
        tx,
        format!(
            "roles.bin listo: {} comunas, {} predios ({:.2} MB).",
            comunas.len(),
            props.len(),
            sz as f64 / (1024.0 * 1024.0)
        ),
    );
    Ok(true)
}

/// Pipeline sharded por comuna (`comunas/<KEY>/roles.rc2`):
/// reutiliza en **0 ms** cada comuna ya procesada (sin red, sin unzip, sin SQLite, sin re-ensamblado)
/// y descarga/parsea en paralelo **únicamente** las comunas nuevas o desactualizadas.
pub fn build_comuna_roles_shards(
    chosen: &[&'static ComunaMeta],
    zips_dir: &Path,
    comunas_dir: &Path,
    active_json: &Path,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<(Vec<crate::data::ActiveComunaEntry>, bool), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    if chosen.is_empty() {
        return Err("No hay comunas seleccionadas.".into());
    }
    let _ = fs::create_dir_all(zips_dir);
    let _ = fs::create_dir_all(comunas_dir);

    let prev_active = crate::data::load_active_comunas(active_json);
    let mut entries: Vec<Option<crate::data::ActiveComunaEntry>> = vec![None; chosen.len()];
    let mut need_work: Vec<(usize, &'static ComunaMeta, PathBuf, PathBuf)> = Vec::new();
    let mut reused = 0usize;

    for (idx, &cm) in chosen.iter().enumerate() {
        let key = cm.sii_code();
        let rc2_p = comunas_dir.join(&key).join("roles.rc2");
        let zip_p = zips_dir.join(format!("{key}.zip"));

        let can_reuse = if !force {
            if let Some((rsz, rmt, code, name, n_props)) = read_rc2_header(&rc2_p) {
                let zip_ok = if zip_p.exists() {
                    let meta = fs::metadata(&zip_p).ok();
                    let age_ok = meta
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.elapsed().ok())
                        .map_or(false, |d| d.as_secs() < SII_ZIP_TTL_SECS);
                    let (zsz, zmt) = file_sig(&zip_p);
                    age_ok && zsz == rsz && zmt == rmt
                } else {
                    true
                };
                if zip_ok {
                    entries[idx] = Some(crate::data::ActiveComunaEntry {
                        key: key.clone(),
                        code,
                        name: if name.is_empty() { cm.name.to_owned() } else { name },
                        num_props: n_props,
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if can_reuse {
            reused += 1;
        } else {
            need_work.push((idx, cm, zip_p, rc2_p));
        }
    }

    let mut parsed_new = 0usize;
    let mut changed = false;
    if !need_work.is_empty() {
        let cache_path = zips_dir.join(".sii_cache.json");
        let cache_init: HashMap<String, SiiCacheEntry> = fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let cache_m = Mutex::new(cache_init);

        let total = need_work.len();
        let next_i = AtomicUsize::new(0);
        let done_i = AtomicUsize::new(0);
        let dl_cnt = AtomicUsize::new(0);
        let kept_cnt = AtomicUsize::new(0);
        let err_cnt = AtomicUsize::new(0);
        let out_m: Mutex<Vec<(usize, Option<crate::data::ActiveComunaEntry>)>> =
            Mutex::new(Vec::with_capacity(total));
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        // Pipeline directo descarga → parseo en paralelo (oculta el tiempo de CPU detrás de la red)
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(6)
            .clamp(4, 8)
            .min(total);

        std::thread::scope(|scope| {
            for wi in 0..workers {
                let next_i = &next_i;
                let done_i = &done_i;
                let dl_cnt = &dl_cnt;
                let kept_cnt = &kept_cnt;
                let err_cnt = &err_cnt;
                let cache_m = &cache_m;
                let need_work = &need_work;
                let out_m = &out_m;
                let first_err = &first_err;
                scope.spawn(move || {
                    let agent = ureq::AgentBuilder::new()
                        .timeout_connect(Duration::from_secs(15))
                        .timeout_read(Duration::from_secs(90))
                        .user_agent(UA)
                        .build();
                    let tmp_dir = std::env::temp_dir()
                        .join(format!("visor_shard_sii_{}_{wi}", std::process::id()));
                    let _ = fs::remove_dir_all(&tmp_dir);
                    let _ = fs::create_dir_all(&tmp_dir);
                    loop {
                        if cancel.load(Ordering::Relaxed) || first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let wi_idx = next_i.fetch_add(1, Ordering::Relaxed);
                        if wi_idx >= total {
                            break;
                        }
                        let (slot_idx, cm, ref zip_p, ref rc2_p) = need_work[wi_idx];
                        let key = cm.sii_code();
                        let url = format!("{SII_DL_PREFIX}{key}.zip");
                        let part_p = zips_dir.join(format!("{key}.zip.part"));

                        let dest_size = fs::metadata(zip_p).map(|m| m.len()).unwrap_or(0);
                        let dest_age_secs = fs::metadata(zip_p)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(u64::MAX);
                        let mut got_zip = false;
                        if !force && dest_size > 0 && dest_age_secs < SII_ZIP_TTL_SECS {
                            kept_cnt.fetch_add(1, Ordering::Relaxed);
                            got_zip = true;
                        }
                        if !got_zip {
                            let prev_entry = if !force && dest_size > 0 {
                                cache_m.lock().unwrap().get(&key).cloned()
                            } else {
                                None
                            };
                            match download_one_zip_conditional(
                                &agent,
                                &url,
                                &part_p,
                                zip_p,
                                prev_entry.as_ref(),
                            ) {
                                Ok(DownloadOutcome::NotModified) => {
                                    kept_cnt.fetch_add(1, Ordering::Relaxed);
                                    got_zip = true;
                                }
                                Ok(DownloadOutcome::Downloaded(mb, meta)) => {
                                    dl_cnt.fetch_add(1, Ordering::Relaxed);
                                    if let Some(hm) = meta {
                                        cache_m.lock().unwrap().insert(key.clone(), hm);
                                    }
                                    send_log(tx, format!("  -> {}: descargado ({mb:.2} MB)", cm.name));
                                    got_zip = true;
                                }
                                Err(e) => {
                                    if dest_size > 0 {
                                        kept_cnt.fetch_add(1, Ordering::Relaxed);
                                        got_zip = true;
                                        send_log(tx, format!("  -> {}: usando copia local ({e})", cm.name));
                                    } else {
                                        err_cnt.fetch_add(1, Ordering::Relaxed);
                                        send_log(tx, format!("  Aviso: {} no disponible ({e})", cm.name));
                                    }
                                }
                            }
                        }

                        if got_zip {
                            let (zsz, zmt) = file_sig(zip_p);
                            let mut reused_rc2 = false;
                            if !force {
                                if let Some((rsz, rmt, code, name, n_props)) = read_rc2_header(rc2_p) {
                                    if zsz == rsz && zmt == rmt {
                                        let ent = crate::data::ActiveComunaEntry {
                                            key: key.clone(),
                                            code,
                                            name: if name.is_empty() { cm.name.to_owned() } else { name },
                                            num_props: n_props,
                                        };
                                        out_m.lock().unwrap().push((slot_idx, Some(ent)));
                                        reused_rc2 = true;
                                    }
                                }
                            }
                            if !reused_rc2 {
                                match parse_one_zip(zip_p, &tmp_dir) {
                                    Ok(Some(cp)) => {
                                        if let Err(e) = save_rc2(rc2_p, zsz, zmt, &cp) {
                                            let mut g = first_err.lock().unwrap();
                                            if g.is_none() { *g = Some(e); }
                                            break;
                                        }
                                        let ent = crate::data::ActiveComunaEntry {
                                            key: key.clone(),
                                            code: cp.comuna_code,
                                            name: if cp.comuna_name.is_empty() { cm.name.to_owned() } else { cp.comuna_name.clone() },
                                            num_props: cp.props.len() as u32,
                                        };
                                        send_log(tx, format!("  -> {}: {} predios listos.", cm.name, cp.props.len()));
                                        out_m.lock().unwrap().push((slot_idx, Some(ent)));
                                    }
                                    Ok(None) => {
                                        send_log(tx, format!("  Aviso: {} no contiene predios disponibles.", cm.name));
                                    }
                                    Err(e) => {
                                        let mut g = first_err.lock().unwrap();
                                        if g.is_none() { *g = Some(e); }
                                        break;
                                    }
                                }
                            }
                        }

                        let d = done_i.fetch_add(1, Ordering::Relaxed) + 1;
                        send_stage(
                            tx,
                            format!("Descargando y preparando comunas ({d}/{total}): {}", cm.name),
                            d as f32 / total as f32,
                        );
                    }
                    let _ = fs::remove_dir_all(&tmp_dir);
                });
            }
        });

        let cache_final = cache_m.into_inner().unwrap();
        if let Ok(json) = serde_json::to_string_pretty(&cache_final) {
            let _ = fs::write(&cache_path, json);
        }

        if cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }
        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
        send_log(
            tx,
            format!(
                "Descargas SII: {} nueva(s), {} al día, {} sin disponibilidad.",
                dl_cnt.load(Ordering::Relaxed),
                kept_cnt.load(Ordering::Relaxed),
                err_cnt.load(Ordering::Relaxed)
            ),
        );
        for (slot_idx, opt) in out_m.into_inner().unwrap_or_default() {
            if opt.is_some() {
                entries[slot_idx] = opt;
                parsed_new += 1;
                changed = true;
            }
        }
    }

    let mut final_list: Vec<crate::data::ActiveComunaEntry> = entries.into_iter().flatten().collect();
    final_list.sort_by_key(|e| e.code);
    if final_list.is_empty() {
        return Err("No se encontraron comunas válidas para cargar en el mapa.".into());
    }
    if prev_active.as_ref() != Some(&final_list) {
        changed = true;
        crate::data::save_active_comunas(active_json, &final_list)?;
    }

    let total_props: u64 = final_list.iter().map(|e| e.num_props as u64).sum();
    send_log(
        tx,
        format!(
            "Mapas comunales listos: {} comuna(s) reutilizadas al instante, {} nueva(s) — {} predios en total.",
            reused, parsed_new, total_props
        ),
    );
    Ok((final_list, changed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_etl_returns_clean_error() {
        let cancel = AtomicBool::new(true);
        let (tx, _rx) = std::sync::mpsc::channel();
        let tmp = std::env::temp_dir().join("visor_roles_cancel_test");
        let res = download_sii_zips(&[&crate::chile::COMUNAS[0]], &tmp, false, &cancel, &tx);
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("cancelada"));
        let res2 = build_roles_bin(&[], &tmp.join("roles.bin"), &tmp.join("cache"), false, &cancel, &tx);
        assert!(res2.is_err());
        assert!(res2.unwrap_err().contains("cancelada"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rc1_cache_roundtrip_matches_original() {
        let tmp = std::env::temp_dir().join("visor_roles_rc1_test");
        let _ = fs::remove_dir_all(&tmp);
        let p = tmp.join("VII_LINARES.rc1");
        let mut arena = Arena::default();
        let (d_off, d_len) = arena.add("AV. EJEMPLO 123");
        let (bc_off, bc_len) = arena.add("7301-1-2");
        let cp = ComunaParsed {
            comuna_name: "LINARES".into(),
            comuna_code: 7301,
            srs_id: 32719,
            origin_mx: 2.0,
            origin_my: 3.0,
            props: vec![RawProp {
                min_x: 1.0, min_y: 2.0, max_x: 3.0, max_y: 4.0,
                area_m2: 1234.5, comuna_idx: 0, destino: b'A' as u16,
                manzana: 500, predio: 12, poly_start: 0, poly_count: 1,
                d_off, d_len, bc_off, bc_len, avaluo: 50_000_000, semestre: 2, agno: 2026,
            }],
            polys: vec![(0, 1)],
            rings: vec![(0, 3)],
            verts_rel: vec![[-1.0, -1.0], [1.0, -1.0], [0.0, 1.0]],
            arena: arena.buf,
        };
        save_rc1(&p, 999, 123456, &cp).unwrap();
        assert!(load_rc1(&p, 1000, 123456).is_none());
        let loaded = load_rc1(&p, 999, 123456).unwrap();
        assert_eq!(loaded.comuna_name, "LINARES");
        assert_eq!(loaded.comuna_code, 7301);
        assert_eq!(loaded.props.len(), 1);
        assert_eq!(loaded.props[0].avaluo, 50_000_000);
        assert_eq!(loaded.verts_rel.len(), 3);
        assert_eq!(loaded.arena, cp.arena);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_rc2_header_reads_exact_name_and_counts() {
        let tmp = std::env::temp_dir().join("visor_roles_rc2_hdr_test");
        let _ = fs::remove_dir_all(&tmp);
        let p = tmp.join("XVI_SAN_CARLOS.rc2");
        let cp = ComunaParsed {
            comuna_name: "SAN CARLOS".into(),
            comuna_code: 16301,
            srs_id: 32719,
            origin_mx: 10.0,
            origin_my: 20.0,
            props: vec![
                RawProp {
                    min_x: 1.0, min_y: 2.0, max_x: 3.0, max_y: 4.0,
                    area_m2: 100.0, comuna_idx: 0, destino: b'A' as u16,
                    manzana: 1, predio: 1, poly_start: 0, poly_count: 1,
                    d_off: 0, d_len: 0, bc_off: 0, bc_len: 0, avaluo: 1, semestre: 2, agno: 2026,
                },
                RawProp {
                    min_x: 1.0, min_y: 2.0, max_x: 3.0, max_y: 4.0,
                    area_m2: 200.0, comuna_idx: 0, destino: b'H' as u16,
                    manzana: 2, predio: 2, poly_start: 0, poly_count: 1,
                    d_off: 0, d_len: 0, bc_off: 0, bc_len: 0, avaluo: 2, semestre: 2, agno: 2026,
                },
            ],
            polys: vec![(0, 1)],
            rings: vec![(0, 3)],
            verts_rel: vec![[-1.0, -1.0], [1.0, -1.0], [0.0, 1.0]],
            arena: Vec::new(),
        };
        save_rc2(&p, 777, 888, &cp).unwrap();
        let hdr = read_rc2_header(&p).expect("read_rc2_header should succeed");
        assert_eq!(hdr, (777, 888, 16301, "SAN CARLOS".to_owned(), 2));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_rc2_props_only_matches_full_record_fields() {
        let tmp = std::env::temp_dir().join("visor_roles_rc2_props_only_test");
        let _ = fs::remove_dir_all(&tmp);
        let p = tmp.join("VII_LINARES.rc2");
        let mut arena = Arena::default();
        let (d1_off, d1_len) = arena.add("FUNDO EL ROBLE");
        let (d2_off, d2_len) = arena.add("CAMINO REAL KM 4");
        let cp = ComunaParsed {
            comuna_name: "LINARES".into(),
            comuna_code: 7301,
            srs_id: 32719,
            origin_mx: 100.0,
            origin_my: 200.0,
            props: vec![
                RawProp {
                    min_x: 1.0, min_y: 2.0, max_x: 3.0, max_y: 4.0,
                    area_m2: 12345.5, comuna_idx: 0, destino: b'A' as u16,
                    manzana: 500, predio: 12, poly_start: 0, poly_count: 1,
                    d_off: d1_off, d_len: d1_len, bc_off: 0, bc_len: 0, avaluo: 50_000_000, semestre: 2, agno: 2026,
                },
                RawProp {
                    min_x: 5.0, min_y: 6.0, max_x: 7.0, max_y: 8.0,
                    area_m2: 6789.0, comuna_idx: 0, destino: b'H' as u16,
                    manzana: 777, predio: 99, poly_start: 0, poly_count: 1,
                    d_off: d2_off, d_len: d2_len, bc_off: 0, bc_len: 0, avaluo: 90_000_000, semestre: 2, agno: 2026,
                },
            ],
            polys: vec![(0, 1)],
            rings: vec![(0, 3)],
            verts_rel: vec![[-1.0, -1.0], [1.0, -1.0], [0.0, 1.0]],
            arena: arena.buf,
        };
        save_rc2(&p, 111, 222, &cp).unwrap();
        let (code, meta) = load_rc2_props_only(&p).expect("props_only must succeed");
        assert_eq!(code, 7301);
        assert_eq!(
            meta,
            vec![
                (500, 12, 12345.5, "FUNDO EL ROBLE".to_owned()),
                (777, 99, 6789.0, "CAMINO REAL KM 4".to_owned()),
            ]
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

