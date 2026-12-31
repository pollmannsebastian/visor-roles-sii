//! Clases de Capacidad de Uso de Suelo **CIREN (`I`–`VIII`)** en Rust puro (`SOIL01`).
//!
//! - Fuente oficial verificada (14 regiones, sin autenticación):
//!   `https://esri.ciren.cl/server/rest/services/IDEMINAGRI/SUELOS_AGROLOGICOS/MapServer` (campo `textcaus`).
//! - Shards incrementales por comuna (`comunas/{codigo}.soil`, **2 bytes/predio** → ~5,8 MB para 2,9M predios).
//! - Cruce espacial acelerado con **grilla hash uniforme** + ray-casting *even-odd* en paralelo (`std::thread::scope`).
//! - Idempotencia estricta: manifiesto por comuna (`sig` + `layer_id`), nunca descarga ni reprocesa comunas ya al día.

use crate::chile::{arcgis_region_tokens, lonlat_to_mercator, region_for_comuna};
use crate::data::{ActiveComunaEntry, Dataset};
use crate::etl_sii::EtlProgress;
use eframe::egui::{self, Color32, RichText};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

pub const CIREN_SOILS_ROOT: &str =
    "https://esri.ciren.cl/server/rest/services/IDEMINAGRI/SUELOS_AGROLOGICOS/MapServer";
const MAGIC: &[u8; 8] = b"SOIL01\0\0";
const HEADER_SIZE: usize = 32; // magic(8) + version(u32) + count(u32) + sig_hash(u64) + layer_id(u32) + pad(u32)
const HTTP_TTL_SECS: u64 = 90 * 86_400; // 90 días caché local para estudios agrológicos

/// Subclases de limitación CIREN (bitmask en `u8`).
pub const SUB_EROSION: u8 = 1 << 0; // e
pub const SUB_HUMEDAD: u8 = 1 << 1; // w
pub const SUB_SUELO: u8 = 1 << 2; // s
pub const SUB_CLIMA: u8 = 1 << 3; // c

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SoilCell {
    /// `0` = sin dato / N.C., `1..=8` = Clase `I`..`VIII`
    pub class: u8,
    /// Bitflags `SUB_*`
    pub subclass: u8,
}

#[derive(Clone, Debug, Default)]
pub struct SoilFilterState {
    /// Bit `0` = sin dato, bits `1..=8` = Clases `I`..`VIII`. `0x01FF` = todas activas.
    pub class_mask: u16,
    pub only_arable: bool, // I–IV
}

impl SoilFilterState {
    pub fn new() -> Self {
        Self {
            class_mask: 0x01FF,
            only_arable: false,
        }
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.only_arable || (self.class_mask & 0x01FF) != 0x01FF
    }

    #[inline]
    pub fn matches(&self, cell: SoilCell) -> bool {
        let cls = cell.class.min(8);
        if self.only_arable && (cls == 0 || cls > 4) {
            return false;
        }
        let bit = 1u16 << cls;
        (self.class_mask & bit) != 0
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.class_mask = 0x01FF;
        self.only_arable = false;
    }
}

pub struct SoilStore {
    pub cells: Vec<SoilCell>,
    pub loaded: bool,
    #[allow(dead_code)]
    pub com_with_data: usize,
}

impl SoilStore {
    pub fn empty() -> Self {
        Self {
            cells: Vec::new(),
            loaded: false,
            com_with_data: 0,
        }
    }

    /// Carga instantánea desde archivos `comunas/{cod}.soil` alineados por corridas contiguas de `comuna_idx`.
    pub fn load_sharded(comunas_dir: &Path, dataset: &Dataset) -> Self {
        let total = dataset.props.len();
        if total == 0 {
            return Self::empty();
        }
        let mut cells = vec![SoilCell::default(); total];
        let mut loaded_comunas = 0usize;

        let mut run_start = 0usize;
        while run_start < total {
            let cidx = dataset.props[run_start].comuna_idx;
            let mut run_end = run_start + 1;
            while run_end < total && dataset.props[run_end].comuna_idx == cidx {
                run_end += 1;
            }
            if let Some(cm) = dataset.comunas.get(cidx as usize) {
                let expected_len = run_end - run_start;
                let p = soil_shard_path(comunas_dir, cm.code);
                if let Ok((shard_cells, _sig, _lid)) = read_soil_shard(&p) {
                    if shard_cells.len() == expected_len {
                        cells[run_start..run_end].copy_from_slice(&shard_cells);
                        loaded_comunas += 1;
                    }
                }
            }
            run_start = run_end;
        }
        Self {
            cells,
            loaded: loaded_comunas > 0,
            com_with_data: loaded_comunas,
        }
    }

    #[inline]
    pub fn get(&self, prop_idx: u32) -> SoilCell {
        if !self.loaded {
            return SoilCell::default();
        }
        self.cells
            .get(prop_idx as usize)
            .copied()
            .unwrap_or_default()
    }
}

pub fn soil_shard_path(comunas_dir: &Path, comuna_code: u32) -> PathBuf {
    comunas_dir.join(format!("{comuna_code}.soil"))
}

pub fn count_existing_soil_shards(comunas_dir: &Path, active: &[ActiveComunaEntry]) -> usize {
    active
        .iter()
        .filter(|e| soil_shard_path(comunas_dir, e.code).exists())
        .count()
}

/// Parsea `textcaus` de CIREN (`"I"`, `"IIs"`, `"IIIw"`, `"IVe"`, `"VIII"`, `"N.C."`).
pub fn parse_textcaus(raw: &str) -> SoilCell {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() || s.contains("N.C") || s == "NC" || s == "S/I" {
        return SoilCell::default();
    }
    let prefixes: &[(&str, u8)] = &[
        ("VIII", 8),
        ("VII", 7),
        ("VI", 6),
        ("IV", 4),
        ("III", 3),
        ("II", 2),
        ("V", 5),
        ("I", 1),
    ];
    let mut cls = 0u8;
    let mut rest = "";
    for &(pfx, val) in prefixes {
        if let Some(r) = s.strip_prefix(pfx) {
            cls = val;
            rest = r;
            break;
        }
    }
    if cls == 0 {
        return SoilCell::default();
    }
    let mut sub = 0u8;
    for ch in rest.chars() {
        match ch {
            'E' => sub |= SUB_EROSION,
            'W' => sub |= SUB_HUMEDAD,
            'S' => sub |= SUB_SUELO,
            'C' => sub |= SUB_CLIMA,
            _ => {}
        }
    }
    SoilCell {
        class: cls,
        subclass: sub,
    }
}

pub fn soil_roman(cls: u8) -> &'static str {
    match cls {
        1 => "I",
        2 => "II",
        3 => "III",
        4 => "IV",
        5 => "V",
        6 => "VI",
        7 => "VII",
        8 => "VIII",
        _ => "Sin dato",
    }
}

pub fn format_soil_label(cell: SoilCell) -> String {
    if cell.class == 0 {
        return "Sin dato".into();
    }
    let mut sub = String::new();
    if (cell.subclass & SUB_EROSION) != 0 {
        sub.push('e');
    }
    if (cell.subclass & SUB_HUMEDAD) != 0 {
        sub.push('w');
    }
    if (cell.subclass & SUB_SUELO) != 0 {
        sub.push('s');
    }
    if (cell.subclass & SUB_CLIMA) != 0 {
        sub.push('c');
    }
    if sub.is_empty() {
        format!("Clase {}", soil_roman(cell.class))
    } else {
        format!("Clase {}{}", soil_roman(cell.class), sub)
    }
}

pub fn soil_color(cls: u8, alpha: u8) -> Color32 {
    let (r, g, b) = match cls {
        1 => (21, 128, 61),   // verde oscuro (excelente)
        2 => (34, 197, 94),   // verde
        3 => (132, 204, 22),  // lima
        4 => (234, 179, 8),   // amarillo (límite arable)
        5 => (249, 115, 22),  // naranjo
        6 => (234, 88, 12),   // naranjo oscuro
        7 => (220, 38, 38),   // rojo
        8 => (153, 27, 27),   // rojo oscuro (no agrícola)
        _ => return Color32::TRANSPARENT,
    };
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

pub fn write_soil_shard(path: &Path, cells: &[SoilCell], sig_hash: u64, layer_id: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Error creando dir suelo: {e}"))?;
    }
    let tmp = path.with_extension("soil.tmp");
    let mut f = File::create(&tmp).map_err(|e| format!("Error creando {}: {e}", tmp.display()))?;
    f.write_all(MAGIC).map_err(|e| e.to_string())?;
    f.write_all(&1u32.to_le_bytes()).map_err(|e| e.to_string())?;
    f.write_all(&(cells.len() as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    f.write_all(&sig_hash.to_le_bytes()).map_err(|e| e.to_string())?;
    f.write_all(&layer_id.to_le_bytes()).map_err(|e| e.to_string())?;
    f.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(cells.len() * 2);
    for c in cells {
        buf.push(c.class);
        buf.push(c.subclass);
    }
    f.write_all(&buf).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())?;
    drop(f);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| format!("Error moviendo {}: {e}", path.display()))
}

pub fn read_soil_shard(path: &Path) -> Result<(Vec<SoilCell>, u64, u32), String> {
    let mut buf = Vec::new();
    File::open(path)
        .map_err(|e| e.to_string())?
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() < HEADER_SIZE || &buf[0..8] != MAGIC {
        return Err("El archivo guardado de calidad de suelo está incompleto; vuelve a descargarlo.".into());
    }
    let count = u32::from_le_bytes(buf[12..16].try_into().unwrap()) as usize;
    let sig_hash = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    let layer_id = u32::from_le_bytes(buf[24..28].try_into().unwrap());
    if buf.len() < HEADER_SIZE + count * 2 {
        return Err("El archivo guardado de calidad de suelo está incompleto; vuelve a descargarlo.".into());
    }
    let mut cells = Vec::with_capacity(count);
    let data = &buf[HEADER_SIZE..HEADER_SIZE + count * 2];
    for i in 0..count {
        cells.push(SoilCell {
            class: data[i * 2],
            subclass: data[i * 2 + 1],
        });
    }
    Ok((cells, sig_hash, layer_id))
}

#[derive(Clone)]
struct SoilPoly {
    cell: SoilCell,
    rings: Vec<Vec<(f64, f64)>>, // Web Mercator absoluto
    bbox: (f64, f64, f64, f64),
}

struct SoilGrid {
    polys: Vec<SoilPoly>,
    min_x: f64,
    min_y: f64,
    cell_w: f64,
    cell_h: f64,
    nx: usize,
    ny: usize,
    buckets: Vec<Vec<u32>>,
}

impl SoilGrid {
    fn build_clamped(polys: Vec<SoilPoly>, clamp_bbox: Option<(f64, f64, f64, f64)>) -> Self {
        let (mut min_x, mut min_y, mut max_x, mut max_y) = if let Some(cb) = clamp_bbox {
            cb
        } else {
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            for p in &polys {
                x0 = x0.min(p.bbox.0);
                y0 = y0.min(p.bbox.1);
                x1 = x1.max(p.bbox.2);
                y1 = y1.max(p.bbox.3);
            }
            (x0, y0, x1, y1)
        };
        if min_x.is_finite() {
            min_x -= 50.0;
            min_y -= 50.0;
            max_x += 50.0;
            max_y += 50.0;
        }
        if !min_x.is_finite() || polys.is_empty() {
            return Self {
                polys,
                min_x: 0.0,
                min_y: 0.0,
                cell_w: 1.0,
                cell_h: 1.0,
                nx: 1,
                ny: 1,
                buckets: vec![Vec::new()],
            };
        }
        let side = (polys.len() as f64).sqrt().clamp(8.0, 128.0).ceil() as usize;
        let nx = side;
        let ny = side;
        let cell_w = ((max_x - min_x).max(1.0)) / nx as f64;
        let cell_h = ((max_y - min_y).max(1.0)) / ny as f64;
        let mut buckets = vec![Vec::new(); nx * ny];
        for (pi, p) in polys.iter().enumerate() {
            if p.bbox.2 < min_x || p.bbox.0 > max_x || p.bbox.3 < min_y || p.bbox.1 > max_y {
                continue;
            }
            let x0 = (((p.bbox.0 - min_x) / cell_w).floor() as isize).clamp(0, nx as isize - 1) as usize;
            let x1 = (((p.bbox.2 - min_x) / cell_w).floor() as isize).clamp(0, nx as isize - 1) as usize;
            let y0 = (((p.bbox.1 - min_y) / cell_h).floor() as isize).clamp(0, ny as isize - 1) as usize;
            let y1 = (((p.bbox.3 - min_y) / cell_h).floor() as isize).clamp(0, ny as isize - 1) as usize;
            for gy in y0..=y1 {
                for gx in x0..=x1 {
                    buckets[gy * nx + gx].push(pi as u32);
                }
            }
        }
        Self {
            polys,
            min_x,
            min_y,
            cell_w,
            cell_h,
            nx,
            ny,
            buckets,
        }
    }

    #[allow(dead_code)]
    fn build(polys: Vec<SoilPoly>) -> Self {
        Self::build_clamped(polys, None)
    }

    #[inline]
    fn query_point(&self, mx: f64, my: f64) -> SoilCell {
        if self.polys.is_empty() {
            return SoilCell::default();
        }
        let gx = ((mx - self.min_x) / self.cell_w).floor() as isize;
        let gy = ((my - self.min_y) / self.cell_h).floor() as isize;
        if gx < 0 || gy < 0 || gx >= self.nx as isize || gy >= self.ny as isize {
            return SoilCell::default();
        }
        let bucket = &self.buckets[gy as usize * self.nx + gx as usize];
        for &pi in bucket {
            let p = &self.polys[pi as usize];
            if mx < p.bbox.0 || mx > p.bbox.2 || my < p.bbox.1 || my > p.bbox.3 {
                continue;
            }
            if point_in_rings_even_odd(mx, my, &p.rings) {
                return p.cell;
            }
        }
        SoilCell::default()
    }
}

#[inline]
fn point_in_rings_even_odd(px: f64, py: f64, rings: &[Vec<(f64, f64)>]) -> bool {
    let mut inside = false;
    for ring in rings {
        let n = ring.len();
        if n < 3 {
            continue;
        }
        let mut j = n - 1;
        for i in 0..n {
            let (xi, yi) = ring[i];
            let (xj, yj) = ring[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                inside = !inside;
            }
            j = i;
        }
    }
    inside
}

fn hash_u64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn is_fresh_file(path: &Path, ttl_secs: u64) -> bool {
    fs::metadata(path)
        .ok()
        .filter(|m| m.len() > 0)
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map_or(false, |d| d.as_secs() < ttl_secs)
}

fn http_json_cached(agent: &ureq::Agent, url: &str, cache_dir: &Path, force: bool) -> Result<Value, String> {
    let _ = fs::create_dir_all(cache_dir);
    let cp = cache_dir.join(format!("soil_{:016x}.json", hash_u64(url)));
    if !force && is_fresh_file(&cp, HTTP_TTL_SECS) {
        if let Ok(raw) = fs::read_to_string(&cp) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return Ok(v);
            }
        }
    }
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("Error consultando CIREN Suelos: {e}"))?;
    let body = resp.into_string().map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    if val.get("error").is_none() {
        let _ = fs::write(&cp, &body);
    }
    Ok(val)
}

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

fn fetch_soil_layers(agent: &ureq::Agent, cache_dir: &Path, force: bool) -> Result<Vec<(u32, String)>, String> {
    let url = format!("{CIREN_SOILS_ROOT}?f=json");
    let v = http_json_cached(agent, &url, cache_dir, force)?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("layers").and_then(|x| x.as_array()) {
        for item in arr {
            if let (Some(id), Some(name)) = (
                item.get("id").and_then(|x| x.as_u64()),
                item.get("name").and_then(|x| x.as_str()),
            ) {
                out.push((id as u32, name.to_owned()));
            }
        }
    }
    Ok(out)
}

fn match_layer_for_comuna(layers: &[(u32, String)], comuna_code: u32, comuna_name: &str) -> Option<u32> {
    let reg = region_for_comuna(comuna_code, comuna_name);
    let norm_tokens: Vec<String> = arcgis_region_tokens(reg.roman)
        .iter()
        .map(|t| crate::chile::normalize_name(t))
        .collect();
    layers.iter().find_map(|(id, name)| {
        let up = crate::chile::normalize_name(name);
        if norm_tokens.iter().any(|t| !t.is_empty() && up.contains(t.as_str())) {
            Some(*id)
        } else {
            None
        }
    })
}

fn fetch_soil_polys_for_bbox(
    agent: &ureq::Agent,
    layer_id: u32,
    min_lon: f64,
    min_lat: f64,
    max_lon: f64,
    max_lat: f64,
    cache_dir: &Path,
    force: bool,
    cancel: &AtomicBool,
) -> Result<Vec<SoilPoly>, String> {
    let _ = fs::create_dir_all(cache_dir);
    let mut polys = Vec::new();
    let mut offset = 0usize;
    let page = 1000usize;
    let geom = format!("{min_lon:.5},{min_lat:.5},{max_lon:.5},{max_lat:.5}");
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelado por el usuario.".into());
        }
        let url = format!(
            "{CIREN_SOILS_ROOT}/{layer_id}/query?geometry={}&geometryType=esriGeometryEnvelope&inSR=4326&spatialRel=esriSpatialRelIntersects&outFields=textcaus&outSR=4326&geometryPrecision=5&returnGeometry=true&resultRecordCount={page}&resultOffset={offset}&f=json",
            urlencode(&geom)
        );
        let v = http_json_cached(agent, &url, cache_dir, force)?;
        let Some(feats) = v.get("features").and_then(|x| x.as_array()) else {
            break;
        };
        if feats.is_empty() {
            break;
        }
        for feat in feats {
            let txt = feat
                .get("attributes")
                .and_then(|a| a.get("textcaus").or_else(|| a.get("TEXTCAUS")))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let cell = parse_textcaus(txt);
            if cell.class == 0 {
                continue;
            }
            let Some(raw_rings) = feat
                .get("geometry")
                .and_then(|g| g.get("rings"))
                .and_then(|r| r.as_array())
            else {
                continue;
            };
            let mut rings = Vec::with_capacity(raw_rings.len());
            let mut bx0 = f64::INFINITY;
            let mut by0 = f64::INFINITY;
            let mut bx1 = f64::NEG_INFINITY;
            let mut by1 = f64::NEG_INFINITY;
            for rr in raw_rings {
                let Some(pts) = rr.as_array() else {
                    continue;
                };
                let mut ring = Vec::with_capacity(pts.len());
                for pt in pts {
                    if let (Some(lon), Some(lat)) = (
                        pt.get(0).and_then(|x| x.as_f64()),
                        pt.get(1).and_then(|x| x.as_f64()),
                    ) {
                        let (mx, my) = lonlat_to_mercator(lon, lat);
                        bx0 = bx0.min(mx);
                        by0 = by0.min(my);
                        bx1 = bx1.max(mx);
                        by1 = by1.max(my);
                        ring.push((mx, my));
                    }
                }
                if ring.len() >= 3 {
                    rings.push(ring);
                }
            }
            if !rings.is_empty() && bx0.is_finite() {
                polys.push(SoilPoly {
                    cell,
                    rings,
                    bbox: (bx0, by0, bx1, by1),
                });
            }
        }
        let exceeded = v
            .get("exceededTransferLimit")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if !exceeded || feats.len() < page {
            break;
        }
        offset += page;
        if offset > 50_000 {
            break;
        }
    }
    Ok(polys)
}

/// Descarga y genera shards incrementales `.soil` solo para las comunas que falten o cambiaron.
pub fn build_soil_shards(
    comunas_dir: &Path,
    cache_dir: &Path,
    active: &[ActiveComunaEntry],
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<usize, String> {
    if active.is_empty() {
        return Ok(0);
    }
    let agent = ureq::builder()
        .timeout(Duration::from_secs(45))
        .user_agent("VisorRoles/4.0 (CIREN Suelos)")
        .build();
    let _ = tx.send(EtlProgress::Stage {
        label: "Consultando estudios de calidad de suelo en CIREN...".into(),
        frac: 0.05,
    });
    let layers = fetch_soil_layers(&agent, cache_dir, force)?;
    if layers.is_empty() {
        return Err("El servicio de suelos de CIREN no está disponible en este momento.".into());
    }

    let mut built = 0usize;
    let mut skipped = 0usize;
    let total = active.len();

    for (i, entry) in active.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelado por el usuario.".into());
        }
        let code = entry.code;
        let rc2_primary = comunas_dir.join(&entry.key).join("roles.rc2");
        let roles_shard = comunas_dir.join(format!("{}.roles", entry.key));
        let roles_shard_alt = comunas_dir.join(format!("{code}.roles"));
        let r_path = if rc2_primary.exists() {
            rc2_primary
        } else if roles_shard.exists() {
            roles_shard
        } else if roles_shard_alt.exists() {
            roles_shard_alt
        } else {
            continue;
        };
        let Some(layer_id) = match_layer_for_comuna(&layers, code, &entry.name) else {
            skipped += 1;
            continue;
        };
        let r_meta = fs::metadata(&r_path).ok();
        let r_sz = r_meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let r_mt = r_meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let sig_hash = hash_u64(&format!("{code}:{r_sz}:{r_mt}:{layer_id}"));
        let out_p = soil_shard_path(comunas_dir, code);
        if !force && out_p.exists() {
            if let Ok((_c, old_sig, old_lid)) = read_soil_shard(&out_p) {
                if old_sig == sig_hash && old_lid == layer_id {
                    skipped += 1;
                    continue;
                }
            }
        }

        let frac = 0.08 + (i as f32 / total.max(1) as f32) * 0.88;
        let _ = tx.send(EtlProgress::Stage {
            label: format!("Revisando calidad de suelo en {} ({} de {total})...", entry.name, i + 1),
            frac,
        });

        let Some(cp) = crate::etl_sii::load_rc2_unverified(&r_path) else {
            continue;
        };
        if cp.props.is_empty() {
            continue;
        }
        let mut abs_min_x = f64::INFINITY;
        let mut abs_min_y = f64::INFINITY;
        let mut abs_max_x = f64::NEG_INFINITY;
        let mut abs_max_y = f64::NEG_INFINITY;
        for p in &cp.props {
            abs_min_x = abs_min_x.min(p.min_x);
            abs_min_y = abs_min_y.min(p.min_y);
            abs_max_x = abs_max_x.max(p.max_x);
            abs_max_y = abs_max_y.max(p.max_y);
        }
        let (min_lon, min_lat) = crate::geo::mercator_to_lonlat(abs_min_x, abs_min_y);
        let (max_lon, max_lat) = crate::geo::mercator_to_lonlat(abs_max_x, abs_max_y);
        let pad = 0.015;
        let polys = fetch_soil_polys_for_bbox(
            &agent,
            layer_id,
            min_lon - pad,
            min_lat - pad,
            max_lon + pad,
            max_lat + pad,
            cache_dir,
            force,
            cancel,
        )?;
        let grid = SoilGrid::build_clamped(polys, Some((abs_min_x, abs_min_y, abs_max_x, abs_max_y)));

        let n = cp.props.len();
        let mut cells = vec![SoilCell::default(); n];
        let n_threads = std::thread::available_parallelism()
            .map(|v| v.get().min(8))
            .unwrap_or(2)
            .max(1);
        let chunk = (n + n_threads - 1) / n_threads;
        std::thread::scope(|s| {
            for (ti, slice) in cells.chunks_mut(chunk).enumerate() {
                let start = ti * chunk;
                let props_ref = &cp.props;
                let grid_ref = &grid;
                s.spawn(move || {
                    for (li, out) in slice.iter_mut().enumerate() {
                        let p = &props_ref[start + li];
                        let mx = 0.5 * (p.min_x + p.max_x);
                        let my = 0.5 * (p.min_y + p.max_y);
                        *out = grid_ref.query_point(mx, my);
                    }
                });
            }
        });

        write_soil_shard(&out_p, &cells, sig_hash, layer_id)?;
        built += 1;
    }

    let _ = tx.send(EtlProgress::Log(format!(
        "✓ Calidad de suelo lista: {built} comuna(s) actualizada(s) y {skipped} que ya estaban al día."
    )));
    Ok(built)
}

/// Panel de filtro compacto de Clases de Suelo CIREN (`I`–`VIII`).
pub fn draw_soil_filters_ui(ui: &mut egui::Ui, state: &mut SoilFilterState) -> bool {
    let mut changed = false;
    ui.label(
        RichText::new("Calidad de Suelo (Clases I a VIII)")
            .small()
            .strong()
            .color(Color32::from_rgb(132, 204, 22)),
    );
    if ui
        .checkbox(&mut state.only_arable, "Solo tierras cultivables (Clases I a IV)")
        .changed()
    {
        changed = true;
    }
    ui.horizontal_wrapped(|ui| {
        for cls in 1u8..=8 {
            let bit = 1u16 << cls;
            let mut on = (state.class_mask & bit) != 0;
            let col = soil_color(cls, 220);
            if ui
                .selectable_label(on, RichText::new(soil_roman(cls)).small().color(if on { col } else { Color32::GRAY }))
                .clicked()
            {
                on = !on;
                if on {
                    state.class_mask |= bit;
                } else {
                    state.class_mask &= !bit;
                }
                changed = true;
            }
        }
        let bit0 = 1u16;
        let on0 = (state.class_mask & bit0) != 0;
        if ui
            .selectable_label(on0, RichText::new("Sin estudio").small())
            .on_hover_text("Incluir propiedades que aún no tienen estudio de suelo")
            .clicked()
        {
            if on0 {
                state.class_mask &= !bit0;
            } else {
                state.class_mask |= bit0;
            }
            changed = true;
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_textcaus_handles_classes_and_subclasses() {
        assert_eq!(parse_textcaus("I"), SoilCell { class: 1, subclass: 0 });
        assert_eq!(parse_textcaus("IIs"), SoilCell { class: 2, subclass: SUB_SUELO });
        assert_eq!(parse_textcaus("IIIew"), SoilCell { class: 3, subclass: SUB_EROSION | SUB_HUMEDAD });
        assert_eq!(parse_textcaus("VIII"), SoilCell { class: 8, subclass: 0 });
        assert_eq!(parse_textcaus("N.C."), SoilCell::default());
        assert_eq!(format_soil_label(parse_textcaus("IVs")), "Clase IVs");
    }

    #[test]
    fn soil_shard_roundtrip_and_spatial_grid_lookup() {
        let dir = std::env::temp_dir().join(format!("visor_roles_soil_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = soil_shard_path(&dir, 7301);
        let cells = vec![
            SoilCell { class: 1, subclass: 0 },
            SoilCell { class: 3, subclass: SUB_HUMEDAD },
            SoilCell::default(),
        ];
        write_soil_shard(&p, &cells, 123456, 5).unwrap();
        let (loaded, sig, lid) = read_soil_shard(&p).unwrap();
        assert_eq!(loaded, cells);
        assert_eq!((sig, lid), (123456, 5));

        let grid = SoilGrid::build(vec![SoilPoly {
            cell: SoilCell { class: 2, subclass: SUB_SUELO },
            rings: vec![vec![(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0)]],
            bbox: (0.0, 0.0, 100.0, 100.0),
        }]);
        assert_eq!(grid.query_point(50.0, 50.0).class, 2);
        assert_eq!(grid.query_point(150.0, 50.0).class, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn soil_filter_bitmask_works() {
        let mut f = SoilFilterState::new();
        assert!(!f.is_active());
        f.only_arable = true;
        assert!(f.matches(SoilCell { class: 2, subclass: 0 }));
        assert!(!f.matches(SoilCell { class: 7, subclass: 0 }));
    }
}
