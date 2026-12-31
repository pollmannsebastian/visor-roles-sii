//! Procesador nativo paralelo en Rust de **Detalle Catastral y Rol de Cobro SII (2018–2026)**.
//!
//! Incluye:
//! - Caché incremental por **recortes regionales comprimidos** (`cache_etl/catastro_slices/`):
//!   al leer un archivo nacional por primera vez, se particiona en una sola pasada por las 16 regiones.
//!   Al sumar nuevas comunas o regiones después, **jamás** se vuelve a leer el archivo nacional de GB.
//! - Escaneo paralelo multi-hilo con pre-filtro rápido en bytes (sin asignaciones innecesarias).
//! - Manifiesto exacto para omitir reconstrucción si `catastro.bin` ya está al día.

use crate::chile::{region_for_comuna, REGIONS};
use crate::etl_sii::EtlProgress;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use zip::ZipArchive;

const SNAP_FLAG_ASEO: u8 = 1 << 0;
const SNAP_FLAG_DETALLE: u8 = 1 << 1;
const SNAP_FLAG_ROL_COBRO: u8 = 1 << 2;
const SNAP_FLAG_EXENCION_INDEF: u8 = 1 << 3;

const PERIOD_FLAG_A: u8 = 1 << 0;
const PERIOD_FLAG_N: u8 = 1 << 1;
const PERIOD_FLAG_RC: u8 = 1 << 2;

type RoleKey = (u32, u32, u32);
type PeriodKey = (u16, u8);

#[derive(Clone, Default)]
struct ConstLine {
    linea: u16,
    material: [u8; 2],
    calidad: u8,
    anio: u16,
    superficie: f32,
    destino: u8,
    condicion: [u8; 2],
    pisos: u8,
    es_m3: u8,
}

impl ConstLine {
    fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..4].copy_from_slice(&self.superficie.max(0.0).to_le_bytes());
        b[4..6].copy_from_slice(&self.linea.to_le_bytes());
        b[6..8].copy_from_slice(&self.anio.to_le_bytes());
        b[8..10].copy_from_slice(&self.material);
        b[10..12].copy_from_slice(&self.condicion);
        b[12] = self.calidad;
        b[13] = self.destino;
        b[14] = self.pisos;
        b[15] = self.es_m3;
        b
    }
}

#[derive(Clone, Default)]
struct SoilLine {
    codigo: [u8; 2],
    superficie_ha: f32,
}

impl SoilLine {
    fn to_bytes(&self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..4].copy_from_slice(&self.superficie_ha.max(0.0).to_le_bytes());
        b[4..6].copy_from_slice(&self.codigo);
        b
    }
}

#[derive(Clone, Default)]
struct SnapshotRec {
    serie: u8,
    ubicacion: u8,
    destino: u8,
    direccion: String,
    avaluo_total: u64,
    avaluo_exento: u64,
    contrib_semestral: u64,
    cuota_trimestral: u64,
    anio_termino_exencion: u16,
    terreno_m2: f64,
    bc1: String,
    bc2: String,
    padre: String,
    flags: u8,
    constructions: Vec<ConstLine>,
    soils: Vec<SoilLine>,
}

fn is_m3_mat(m: [u8; 2]) -> u8 {
    if matches!(&m, b"SA" | b"SB" | b"EA" | b"EB") {
        1
    } else {
        0
    }
}

fn decode_latin1_or_utf8(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_owned(),
        Err(_) => raw.iter().map(|&b| b as char).collect(),
    }
}

fn detect_period(hint: &str) -> Option<PeriodKey> {
    let bytes = hint.as_bytes();
    // Buscar patrón 20XX_1 / 20XX_2 / 20XX1 / 20XX2
    for i in 0..bytes.len().saturating_sub(4) {
        if bytes[i] == b'2'
            && bytes[i + 1] == b'0'
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
        {
            let year = ((bytes[i] - b'0') as u16) * 1000
                + ((bytes[i + 1] - b'0') as u16) * 100
                + ((bytes[i + 2] - b'0') as u16) * 10
                + ((bytes[i + 3] - b'0') as u16);
            if !(2010..=2035).contains(&year) {
                continue;
            }
            for &sep in bytes[i + 4..].iter().take(4) {
                if sep == b'1' || sep == b'2' {
                    return Some((year, sep - b'0'));
                }
            }
        }
    }
    None
}

fn classify_name(name: &str) -> Option<&'static str> {
    let up = Path::new(name)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_uppercase();
    if up.contains("BRORGA2441AL") || up.contains("BRTMPCATASAL") || up.contains("CATASAL") {
        Some("AL")
    } else if up.contains("BRORGA2441NL") || up.contains("BRTMPCATASNL") || up.contains("CATASNL") {
        Some("NL")
    } else if up.contains("BRORGA2441A") || up.contains("BRTMPCATASA") || up.contains("CATASA") {
        Some("A")
    } else if up.contains("BRORGA2441N") || up.contains("BRTMPCATASN") || up.contains("CATASN") {
        Some("N")
    } else if up.contains("BRTMPNACROL") || up.contains("NACROL") || up.contains("ROL_COBRO") {
        Some("RC")
    } else {
        None
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ComunaPackEntry {
    comuna_code: u32,
    ftype: String,
    year: u16,
    sem: u8,
    offset: u64,
    len: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FilePackManifest {
    version: u32,
    sig: String,
    entries: Vec<ComunaPackEntry>,
}

#[inline]
fn parse_surface_bytes(raw: &[u8]) -> f32 {
    let t = trim_ascii_bytes(raw);
    if t.is_empty() {
        return 0.0;
    }
    // Fast path: entero o decimal simple sin alocaciones en heap
    let has_comma = memchr::memchr(b',', t).is_some();
    let has_dot = memchr::memchr(b'.', t).is_some();
    let mut int_part = 0u64;
    let mut frac_part = 0u64;
    let mut frac_div = 1.0_f64;
    let mut in_frac = false;
    for &b in t {
        if b.is_ascii_digit() {
            if in_frac {
                if frac_div < 1e9 {
                    frac_part = frac_part * 10 + (b - b'0') as u64;
                    frac_div *= 10.0;
                }
            } else {
                int_part = int_part.saturating_mul(10).saturating_add((b - b'0') as u64);
            }
        } else if b == b',' {
            in_frac = true;
        } else if b == b'.' {
            if !has_comma && has_dot {
                in_frac = true;
            }
            // Si hay coma y punto (ej. 1.234,56), el punto es separador de miles
        }
    }
    ((int_part as f64) + (frac_part as f64) / frac_div).max(0.0) as f32
}

#[inline]
fn parse_soil_ha_bytes(raw: &[u8]) -> f32 {
    let t = trim_ascii_bytes(raw);
    if t.is_empty() {
        return 0.0;
    }
    if t.iter().all(|b| b.is_ascii_digit()) {
        return parse_u64_bytes(t) as f32 / 100.0;
    }
    parse_surface_bytes(t)
}

#[inline]
fn trim_ascii_bytes(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first <= b' ' {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last <= b' ' {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

#[inline]
fn code2_bytes(raw: &[u8]) -> [u8; 2] {
    let mut out = [b' '; 2];
    for (i, &b) in trim_ascii_bytes(raw).iter().take(2).enumerate() {
        out[i] = b.to_ascii_uppercase();
    }
    out
}

#[inline]
fn fmt_rol_bytes(c: &[u8], m: &[u8], p: &[u8]) -> String {
    let ci = parse_u64_bytes(c);
    let mi = parse_u64_bytes(m);
    let pi = parse_u64_bytes(p);
    if ci == 0 && mi == 0 && pi == 0 {
        String::new()
    } else {
        format!("{ci}-{mi}-{pi}")
    }
}

/// Escáner por bloques con SIMD (`memchr`) reutilizando `buf` (cero reservas de 1 MB por bloque).
fn for_each_line_fast_reuse<R: Read>(
    mut rdr: R,
    buf: &mut Vec<u8>,
    cancel: &AtomicBool,
    mut on_line: impl FnMut(&[u8]),
) -> Result<(), String> {
    if buf.is_empty() {
        buf.resize(64 * 1024, 0);
    }
    let mut filled = 0usize;
    let mut step = 0usize;

    loop {
        if (step & 15) == 0 && cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }
        step = step.wrapping_add(1);

        if filled == buf.len() {
            buf.resize(buf.len() * 2, 0);
        }
        let n = rdr
            .read(&mut buf[filled..])
            .map_err(|e| format!("Error leyendo archivo de catastro: {e}"))?;
        if n == 0 {
            if filled > 0 {
                let trimmed = strip_crlf(&buf[..filled]);
                if !trimmed.is_empty() {
                    on_line(trimmed);
                }
            }
            break;
        }
        filled += n;

        let mut start = 0usize;
        while let Some(rel_nl) = memchr::memchr(b'\n', &buf[start..filled]) {
            let nl = start + rel_nl;
            let trimmed = strip_crlf(&buf[start..nl]);
            if !trimmed.is_empty() {
                on_line(trimmed);
            }
            start = nl + 1;
        }

        if start > 0 {
            buf.copy_within(start..filled, 0);
            filled -= start;
        }
    }
    Ok(())
}

/// Escáner por bloques de 1 MB con SIMD (`memchr`) — cero `read_until`, cero copia por línea descartada.
fn for_each_line_fast<R: Read>(rdr: R, cancel: &AtomicBool, on_line: impl FnMut(&[u8])) -> Result<(), String> {
    let mut buf = vec![0u8; 1 << 20];
    for_each_line_fast_reuse(rdr, &mut buf, cancel, on_line)
}

/// Valida que un `FilePackManifest` no provenga de una corrida truncada o envenenada.
fn is_pack_manifest_healthy(fname: &str, mf: &FilePackManifest) -> bool {
    if (mf.version != 2 && mf.version != 4) || mf.entries.is_empty() {
        return false;
    }
    let up = fname.to_ascii_uppercase();
    if up.contains("_NAC_") {
        if up.contains("BRORGA2441") && up.ends_with(".ZIP") {
            // Los volcados nacionales BRORGA2441 traen 4 archivos (~1.300 bloques comunales)
            mf.entries.len() >= 1200
        } else {
            // Un archivo nacional individual (ej. BRTMPNACROL) cubre ~346 comunas
            mf.entries.len() >= 250
        }
    } else {
        true
    }
}

/// Indexador v4 de una sola pasada en memoria (CERO archivos en `%TEMP%`, escritura atómica).
/// Acumula líneas por comuna en buffers de RAM acotados (~48 MB máx. por trabajador) y vuelca
/// bloques Gzip rápidos directo a `data.pack.tmp`, propagando cualquier error de lectura/escritura.
fn index_source_into_comuna_pack(
    path: &Path,
    fsig: &str,
    pdir: &Path,
    cancel: &AtomicBool,
) -> Result<FilePackManifest, String> {
    const FLUSH_THRESHOLD_BYTES: usize = 48 * 1024 * 1024;
    let fname = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let _ = fs::remove_dir_all(pdir);
    fs::create_dir_all(pdir).map_err(|e| format!("{e}"))?;

    let pack_tmp = pdir.join("data.pack.tmp");
    let pack_final = pdir.join("data.pack");
    let mut pack_w = BufWriter::with_capacity(
        1 << 20,
        File::create(&pack_tmp).map_err(|e| format!("No se pudo crear archivo temporal de índice: {e}"))?,
    );
    let mut cur_off = 0u64;
    let mut entries: Vec<ComunaPackEntry> = Vec::with_capacity(1400);

    let flush_buckets = |by_com: &mut HashMap<u32, Vec<u8>>,
                         ft: &'static str,
                         py: u16,
                         ps: u8,
                         pack_w: &mut BufWriter<File>,
                         cur_off: &mut u64,
                         entries: &mut Vec<ComunaPackEntry>|
     -> Result<(), String> {
        if by_com.is_empty() {
            return Ok(());
        }
        let mut coms: Vec<u32> = by_com.keys().copied().collect();
        coms.sort_unstable();
        let mut gz_bytes = Vec::new();
        for com in coms {
            let Some(raw_bytes) = by_com.remove(&com) else { continue };
            if raw_bytes.is_empty() {
                continue;
            }
            gz_bytes.clear();
            gz_bytes.reserve(raw_bytes.len() / 3 + 64);
            {
                let mut enc = GzEncoder::new(&mut gz_bytes, Compression::fast());
                enc.write_all(&raw_bytes).map_err(|e| format!("{e}"))?;
                enc.finish().map_err(|e| format!("{e}"))?;
            }
            let glen = gz_bytes.len() as u64;
            pack_w.write_all(&gz_bytes).map_err(|e| format!("{e}"))?;
            entries.push(ComunaPackEntry {
                comuna_code: com,
                ftype: ft.to_owned(),
                year: py,
                sem: ps,
                offset: *cur_off,
                len: glen,
            });
            *cur_off += glen;
        }
        Ok(())
    };

    let mut ingest_stream = |rdr: &mut dyn Read, ft: &'static str, per: Option<PeriodKey>| -> Result<(), String> {
        let (py, ps) = per.unwrap_or((0, 0));
        let mut by_com: HashMap<u32, Vec<u8>> = HashMap::with_capacity(384);
        let mut buffered_bytes = 0usize;
        let mut flush_err: Option<String> = None;

        for_each_line_fast(rdr, cancel, |trimmed| {
            if flush_err.is_some() || trimmed.len() < 5 {
                return;
            }
            if let Some(com) = parse_comuna_prefix(trimmed) {
                let buf = by_com.entry(com).or_insert_with(|| Vec::with_capacity(8192));
                buf.extend_from_slice(trimmed);
                buf.push(b'\n');
                buffered_bytes += trimmed.len() + 1;
                if buffered_bytes >= FLUSH_THRESHOLD_BYTES {
                    if let Err(e) = flush_buckets(&mut by_com, ft, py, ps, &mut pack_w, &mut cur_off, &mut entries) {
                        flush_err = Some(e);
                    }
                    buffered_bytes = 0;
                }
            }
        })?;
        if let Some(e) = flush_err {
            return Err(e);
        }
        flush_buckets(&mut by_com, ft, py, ps, &mut pack_w, &mut cur_off, &mut entries)
    };

    let res = visit_catastro_archive_streams(path, &fname, cancel, &mut ingest_stream);
    if let Err(e) = res {
        drop(pack_w);
        let _ = fs::remove_dir_all(pdir);
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        drop(pack_w);
        let _ = fs::remove_dir_all(pdir);
        return Err("Operación cancelada por el usuario.".into());
    }
    pack_w.flush().map_err(|e| format!("{e}"))?;
    drop(pack_w);

    if entries.is_empty() {
        let _ = fs::remove_dir_all(pdir);
        return Err(format!("El archivo {fname} no contenía registros catastrales reconocibles."));
    }

    fs::rename(&pack_tmp, &pack_final).map_err(|e| format!("{e}"))?;
    let mf = FilePackManifest {
        version: 4,
        sig: fsig.to_owned(),
        entries,
    };
    let mf_tmp = pdir.join("manifest.json.tmp");
    let mf_final = pdir.join("manifest.json");
    let j = serde_json::to_string(&mf).map_err(|e| format!("{e}"))?;
    fs::write(&mf_tmp, j).map_err(|e| format!("{e}"))?;
    fs::rename(&mf_tmp, &mf_final).map_err(|e| format!("{e}"))?;
    Ok(mf)
}

/// Abre un archivo `.zip`, `.gz` o texto plano de catastro y entrega cada stream interno válido
/// propagando cualquier error de archivo corrupto o bloqueado (jamás silencia errores de E/S).
fn visit_catastro_archive_streams(
    path: &Path,
    fname: &str,
    cancel: &AtomicBool,
    on_stream: &mut dyn FnMut(&mut dyn Read, &'static str, Option<PeriodKey>) -> Result<(), String>,
) -> Result<(), String> {
    let low = fname.to_ascii_lowercase();
    if low.ends_with(".zip") {
        let f = File::open(path).map_err(|e| format!("No se pudo abrir {fname}: {e}"))?;
        let mut z = ZipArchive::new(f).map_err(|e| format!("Archivo comprimido inválido ({fname}): {e}"))?;
        for i in 0..z.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Operación cancelada por el usuario.".into());
            }
            let mut zf = z.by_index(i).map_err(|e| format!("Entrada dañada en {fname}: {e}"))?;
            let inner = zf.name().to_owned();
            let inner_low = inner.to_ascii_lowercase();
            if inner_low.ends_with(".zip") {
                let mut bytes = Vec::with_capacity(zf.size() as usize);
                zf.read_to_end(&mut bytes).map_err(|e| format!("Error leyendo {inner}: {e}"))?;
                let mut nz = ZipArchive::new(std::io::Cursor::new(bytes))
                    .map_err(|e| format!("Sub-archivo comprimido inválido ({inner}): {e}"))?;
                for j in 0..nz.len() {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Operación cancelada por el usuario.".into());
                    }
                    let mut nzf = nz.by_index(j).map_err(|e| format!("Entrada dañada en {inner}: {e}"))?;
                    let n_inner = nzf.name().to_owned();
                    if let Some(ft) = classify_name(&n_inner) {
                        let per = detect_period(&format!("{fname}/{inner}/{n_inner}"));
                        if n_inner.to_ascii_lowercase().ends_with(".gz") {
                            let mut gz = GzDecoder::new(&mut nzf);
                            on_stream(&mut gz, ft, per)?;
                        } else {
                            on_stream(&mut nzf, ft, per)?;
                        }
                    }
                }
            } else if let Some(ft) = classify_name(&inner) {
                let per = detect_period(&format!("{fname}/{inner}"));
                if inner_low.ends_with(".gz") {
                    let mut gz = GzDecoder::new(&mut zf);
                    on_stream(&mut gz, ft, per)?;
                } else {
                    on_stream(&mut zf, ft, per)?;
                }
            }
        }
    } else if low.ends_with(".gz") {
        if let Some(ft) = classify_name(fname) {
            let f = File::open(path).map_err(|e| format!("No se pudo abrir {fname}: {e}"))?;
            let per = detect_period(fname);
            let mut gz = GzDecoder::new(f);
            on_stream(&mut gz, ft, per)?;
        }
    } else if let Some(ft) = classify_name(fname) {
        let mut f = File::open(path).map_err(|e| format!("No se pudo abrir {fname}: {e}"))?;
        let per = detect_period(fname);
        on_stream(&mut f, ft, per)?;
    }
    Ok(())
}

fn write_catastro_v1_from_maps(
    output_bin: &Path,
    periods_flags: &HashMap<PeriodKey, u8>,
    data: HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
) -> Result<u32, String> {
    let mut sorted_periods: Vec<PeriodKey> = periods_flags.keys().copied().collect();
    sorted_periods.sort();
    let p_to_idx: HashMap<PeriodKey, u16> = sorted_periods
        .iter()
        .enumerate()
        .map(|(i, &p)| (p, i as u16))
        .collect();

    let mut by_role: HashMap<RoleKey, Vec<(u16, SnapshotRec)>> = HashMap::new();
    for (pk, bucket) in data {
        let pi = p_to_idx.get(&pk).copied().unwrap_or(0);
        for (rk, rec) in bucket {
            by_role.entry(rk).or_default().push((pi, rec));
        }
    }
    if by_role.is_empty() {
        return Ok(0);
    }
    let mut sorted_roles: Vec<RoleKey> = by_role.keys().copied().collect();
    sorted_roles.sort_unstable();

    let mut arena = Arena::default();
    let mut const_pool: HashMap<u64, u32> = HashMap::new();
    let mut soil_pool: HashMap<u64, u32> = HashMap::new();
    let mut roles_idx_buf = Vec::<u8>::with_capacity(sorted_roles.len() * 20);
    let mut snaps_buf = Vec::<u8>::with_capacity(sorted_roles.len() * 96);
    let mut consts_buf = Vec::<u8>::new();
    let mut soils_buf = Vec::<u8>::new();
    let mut num_roles = 0u32;
    let mut num_snaps = 0u32;
    let mut num_consts = 0u32;
    let mut num_soils = 0u32;

    for rk in sorted_roles {
        let Some(mut entries) = by_role.remove(&rk) else { continue };
        entries.sort_by_key(|&(pi, _)| pi);
        let snap_start = num_snaps;
        let entries_len = entries.len();
        for (pi, mut rec) in entries {
            let mut c_m2 = 0.0_f64;
            let mut c_m3 = 0.0_f64;
            let const_count = rec.constructions.len();
            let const_start = if const_count > 0 {
                rec.constructions.sort_by_key(|x| (x.linea, x.destino, x.material));
                let mut cb = Vec::with_capacity(const_count * 16);
                for cl in &rec.constructions {
                    cb.extend_from_slice(&cl.to_bytes());
                    if cl.es_m3 != 0 { c_m3 += cl.superficie as f64; } else { c_m2 += cl.superficie as f64; }
                }
                let ch = hash_bytes_u64(&cb) ^ ((const_count as u64) << 48);
                if let Some(&hit) = const_pool.get(&ch) {
                    hit
                } else {
                    let start = num_consts;
                    consts_buf.extend_from_slice(&cb);
                    const_pool.insert(ch, start);
                    num_consts += const_count as u32;
                    start
                }
            } else { 0 };

            let soil_count = rec.soils.len();
            let soil_start = if soil_count > 0 {
                rec.soils.sort_by_key(|x| x.codigo);
                let mut sb = Vec::with_capacity(soil_count * 8);
                for sl in &rec.soils {
                    sb.extend_from_slice(&sl.to_bytes());
                }
                let sh = hash_bytes_u64(&sb) ^ ((soil_count as u64) << 48);
                if let Some(&hit) = soil_pool.get(&sh) {
                    hit
                } else {
                    let start = num_soils;
                    soils_buf.extend_from_slice(&sb);
                    soil_pool.insert(sh, start);
                    num_soils += soil_count as u32;
                    start
                }
            } else { 0 };

            let (dir_off, dir_len) = arena.add(&rec.direccion);
            let (bc1_off, bc1_len) = arena.add(&rec.bc1);
            let (bc2_off, bc2_len) = arena.add(&rec.bc2);
            let (pad_off, pad_len) = arena.add(&rec.padre);
            let mut s = [0u8; 96];
            s[0..8].copy_from_slice(&rec.avaluo_total.to_le_bytes());
            s[8..16].copy_from_slice(&rec.avaluo_exento.to_le_bytes());
            s[16..24].copy_from_slice(&rec.contrib_semestral.to_le_bytes());
            s[24..32].copy_from_slice(&rec.cuota_trimestral.to_le_bytes());
            s[32..40].copy_from_slice(&rec.terreno_m2.max(0.0).to_le_bytes());
            s[40..44].copy_from_slice(&(c_m2 as f32).to_le_bytes());
            s[44..48].copy_from_slice(&(c_m3 as f32).to_le_bytes());
            s[48..52].copy_from_slice(&const_start.to_le_bytes());
            s[52..56].copy_from_slice(&soil_start.to_le_bytes());
            s[56..60].copy_from_slice(&dir_off.to_le_bytes());
            s[60..64].copy_from_slice(&bc1_off.to_le_bytes());
            s[64..68].copy_from_slice(&bc2_off.to_le_bytes());
            s[68..72].copy_from_slice(&pad_off.to_le_bytes());
            s[72..74].copy_from_slice(&(const_count.min(65535) as u16).to_le_bytes());
            s[74..76].copy_from_slice(&(soil_count.min(65535) as u16).to_le_bytes());
            s[76..78].copy_from_slice(&pi.to_le_bytes());
            s[78..80].copy_from_slice(&rec.anio_termino_exencion.to_le_bytes());
            s[80..82].copy_from_slice(&(dir_len.min(65535) as u16).to_le_bytes());
            s[82] = bc1_len.min(255) as u8;
            s[83] = bc2_len.min(255) as u8;
            s[84] = pad_len.min(255) as u8;
            s[85] = rec.serie;
            s[86] = rec.ubicacion;
            s[87] = rec.destino;
            s[88] = rec.flags;
            snaps_buf.extend_from_slice(&s);
            num_snaps += 1;
        }
        roles_idx_buf.extend_from_slice(&rk.0.to_le_bytes());
        roles_idx_buf.extend_from_slice(&rk.1.to_le_bytes());
        roles_idx_buf.extend_from_slice(&rk.2.to_le_bytes());
        roles_idx_buf.extend_from_slice(&snap_start.to_le_bytes());
        roles_idx_buf.extend_from_slice(&(entries_len.min(65535) as u16).to_le_bytes());
        roles_idx_buf.extend_from_slice(&0u16.to_le_bytes());
        num_roles += 1;
    }

    let mut periods_buf = Vec::with_capacity(sorted_periods.len() * 4);
    for pk in &sorted_periods {
        periods_buf.extend_from_slice(&pk.0.to_le_bytes());
        periods_buf.push(pk.1);
        periods_buf.push(*periods_flags.get(pk).unwrap_or(&0));
    }

    let periods_off = 96u64;
    let roles_off = periods_off + periods_buf.len() as u64;
    let snaps_off = roles_off + roles_idx_buf.len() as u64;
    let consts_off = snaps_off + snaps_buf.len() as u64;
    let soils_off = consts_off + consts_buf.len() as u64;
    let strings_off = soils_off + soils_buf.len() as u64;

    if let Some(parent) = output_bin.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = output_bin.with_extension("cbin.tmp");
    {
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(&tmp).map_err(|e| format!("{e}"))?);
        w.write_all(b"CATASTV1").map_err(|e| format!("{e}"))?;
        w.write_all(&1u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(sorted_periods.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_roles.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_snaps.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_consts.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_soils.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(arena.buf.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&periods_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&roles_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&snaps_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&consts_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&soils_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&strings_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&[0u8; 12]).map_err(|e| format!("{e}"))?;
        w.write_all(&periods_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&roles_idx_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&snaps_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&consts_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&soils_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&arena.buf).map_err(|e| format!("{e}"))?;
        w.flush().map_err(|e| format!("{e}"))?;
    }
    if output_bin.exists() {
        let _ = fs::remove_file(output_bin);
    }
    fs::rename(&tmp, output_bin).map_err(|e| format!("{e}"))?;
    Ok(num_roles)
}

/// Pipeline sharded por comuna de Catastro SII:
/// - **Salta en 0 ms** todas las comunas cuyo `catastro.cbin` + `catastro.fidx` ya coinciden con la firma.
/// - Para comunas **nuevas o actualizadas**, lee con `seek(offset)` **únicamente** los bytes de esa comuna
///   desde cada `data.pack` indexado y genera `catastro.cbin` + `catastro.fidx` en paralelo.
pub fn build_catastro_comuna_shards(
    catastros_dir: &Path,
    comunas_dir: &Path,
    active: &[crate::data::ActiveComunaEntry],
    packs_cache_dir: &Path,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    use std::io::Seek;
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    let mut files = Vec::new();
    collect_files(catastros_dir, &mut files);
    files.sort();
    if files.is_empty() || active.is_empty() {
        return Ok(false);
    }

    let file_sigs: Vec<String> = files.iter().map(|p| file_sig_hash(p)).collect();
    let files_sig_all = file_sigs.join("|");

    // Identificar comunas faltantes o desactualizadas ANTES de leer ningún pack
    let mut stale: Vec<(usize, String)> = Vec::new();
    let mut skipped = 0usize;
    for (i, ent) in active.iter().enumerate() {
        let cdir = comunas_dir.join(&ent.key);
        let roles_p = cdir.join("roles.rc2");
        let cbin_p = cdir.join("catastro.cbin");
        let fidx_p = cdir.join("catastro.fidx");
        let meta_p = cdir.join("catastro.meta.json");
        let r_sig = file_sig_hash(&roles_p);
        let com_sig = hash_bytes_u64(format!("{r_sig}|{files_sig_all}").as_bytes());
        let com_sig_hex = format!("{com_sig:016x}");
        let up_to_date = if !force && cbin_p.exists() && fidx_p.exists() {
            fs::read_to_string(&meta_p)
                .ok()
                .and_then(|s| serde_json::from_str::<CatastroManifest>(&s).ok())
                .map_or(false, |m| m.sig == com_sig_hex)
        } else {
            false
        };
        if up_to_date {
            skipped += 1;
        } else {
            stale.push((i, com_sig_hex));
        }
    }

    if stale.is_empty() {
        let _ = tx.send(EtlProgress::Log(format!(
            "✓ Historial de avalúos y detalle SII al día en tus {skipped} comuna(s)."
        )));
        return Ok(false);
    }

    let _ = fs::create_dir_all(packs_cache_dir);
    let total_f = files.len();
    let pack_hits = AtomicUsize::new(0);
    let pack_built = AtomicUsize::new(0);
    let direct_streamed = AtomicUsize::new(0);
    let done_f = AtomicUsize::new(0);
    let next_f = AtomicUsize::new(0);
    let packs_m: Mutex<Vec<(PathBuf, FilePackManifest)>> = Mutex::new(Vec::with_capacity(total_f));
    let uncached_files_m: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    // Si hay <= 64 comunas pendientes, es mucho más rápido filtrar los archivos grandes no indexados
    // directamente en memoria con SIMD + tabla L1 (sin comprimir las otras 300+ comunas a disco).
    let prefer_direct_stream = stale.len() <= 64;

    let hw_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let f_workers = hw_threads.min(4).min(total_f).max(1);

    std::thread::scope(|scope| {
        for _ in 0..f_workers {
            let next_f = &next_f;
            let done_f = &done_f;
            let pack_hits = &pack_hits;
            let pack_built = &pack_built;
            let packs_m = &packs_m;
            let uncached_files_m = &uncached_files_m;
            let files = &files;
            let file_sigs = &file_sigs;
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) { break; }
                let fi = next_f.fetch_add(1, Ordering::Relaxed);
                if fi >= total_f { break; }
                let path = &files[fi];
                let fsig = &file_sigs[fi];
                let fname = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let pdir = packs_cache_dir.join(fsig);
                let mp = pdir.join("manifest.json");
                let cached = if !force && pdir.join("data.pack").exists() {
                    fs::read_to_string(&mp)
                        .ok()
                        .and_then(|s| serde_json::from_str::<FilePackManifest>(&s).ok())
                        .filter(|m| m.sig == *fsig && is_pack_manifest_healthy(&fname, m))
                } else {
                    None
                };
                if let Some(mf) = cached {
                    pack_hits.fetch_add(1, Ordering::Relaxed);
                    packs_m.lock().unwrap().push((pdir.join("data.pack"), mf));
                } else {
                    // Limpiar eventual manifiesto antiguo truncado
                    if pdir.exists() {
                        let _ = fs::remove_dir_all(&pdir);
                    }
                    let file_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                    if prefer_direct_stream && file_len >= 8 * 1024 * 1024 {
                        uncached_files_m.lock().unwrap().push(fi);
                    } else {
                        match index_source_into_comuna_pack(path, fsig, &pdir, cancel) {
                            Ok(mf) => {
                                pack_built.fetch_add(1, Ordering::Relaxed);
                                let _ = tx.send(EtlProgress::Log(format!(
                                    "  ✓ Archivo preparado para consulta rápida: {fname}"
                                )));
                                packs_m.lock().unwrap().push((pdir.join("data.pack"), mf));
                            }
                            Err(e) => {
                                let _ = tx.send(EtlProgress::Log(format!("  Aviso en {fname}: {e}")));
                            }
                        }
                    }
                }
                let d = done_f.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = tx.send(EtlProgress::Stage {
                    label: format!("Revisando archivos históricos SII ({d} de {total_f}): {fname}"),
                    frac: 0.25 * (d as f32 / total_f as f32),
                });
            });
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }

    let packs = packs_m.into_inner().unwrap_or_default();
    let mut uncached_files = uncached_files_m.into_inner().unwrap_or_default();
    uncached_files.sort_unstable();

    // Índice en RAM: comuna_code -> lista de (pack_idx, entry)
    let mut by_comuna_blocks: HashMap<u32, Vec<(usize, &ComunaPackEntry)>> = HashMap::new();
    for (pi, (_pp, mf)) in packs.iter().enumerate() {
        for ent in &mf.entries {
            by_comuna_blocks.entry(ent.comuna_code).or_default().push((pi, ent));
        }
    }

    // Pre-cargar metadatos ligeros de las comunas pendientes para filtrar en O(1)
    struct StaleComunaCtx {
        ai: usize,
        com_sig_hex: String,
        code: u32,
        allowed_com: HashSet<u32>,
        allowed_roles: HashSet<RoleKey>,
        prop_keys: Vec<RoleKey>,
        prop_areas: Vec<f32>,
        prop_dirs: Vec<String>,
    }

    let mut stale_ctxs: Vec<StaleComunaCtx> = Vec::with_capacity(stale.len());
    let mut stale_lut = vec![u16::MAX; 65536];
    let mut union_comunas: HashSet<u32> = HashSet::with_capacity(stale.len());
    let mut union_roles: HashSet<RoleKey> = HashSet::new();

    for (ai, com_sig_hex) in stale {
        let ent = &active[ai];
        let roles_p = comunas_dir.join(&ent.key).join("roles.rc2");
        let Some((_rc_code, props_meta)) = crate::etl_sii::load_rc2_props_only(&roles_p) else {
            continue;
        };
        let slot = stale_ctxs.len();
        if (ent.code as usize) < stale_lut.len() {
            stale_lut[ent.code as usize] = slot as u16;
        }
        union_comunas.insert(ent.code);
        let mut allowed_com = HashSet::with_capacity(1);
        allowed_com.insert(ent.code);
        let mut allowed_roles = HashSet::with_capacity(props_meta.len());
        let mut prop_keys = Vec::with_capacity(props_meta.len());
        let mut prop_areas = Vec::with_capacity(props_meta.len());
        let mut prop_dirs = Vec::with_capacity(props_meta.len());
        for (manzana, predio, area_m2, ds) in props_meta {
            let rk = (ent.code, manzana, predio);
            allowed_roles.insert(rk);
            if !uncached_files.is_empty() {
                union_roles.insert(rk);
            }
            prop_keys.push(rk);
            prop_areas.push(area_m2);
            prop_dirs.push(ds);
        }
        stale_ctxs.push(StaleComunaCtx {
            ai,
            com_sig_hex,
            code: ent.code,
            allowed_com,
            allowed_roles,
            prop_keys,
            prop_areas,
            prop_dirs,
        });
    }

    // Si hay archivos grandes sin pack en caché, filtrarlos en 1 sola pasada directa en RAM (0 %TEMP%, 0 Gzip)
    let mut direct_per_slot: Vec<(HashMap<PeriodKey, u8>, HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>)> =
        (0..stale_ctxs.len()).map(|_| (HashMap::new(), HashMap::new())).collect();

    if !uncached_files.is_empty() && !stale_ctxs.is_empty() {
        let total_u = uncached_files.len();
        let next_u = AtomicUsize::new(0);
        let done_u = AtomicUsize::new(0);
        let partials_m: Mutex<Vec<(HashMap<PeriodKey, u8>, HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>)>> =
            Mutex::new(Vec::new());
        let u_workers = hw_threads.min(4).min(total_u).max(1);

        std::thread::scope(|scope| {
            for _ in 0..u_workers {
                let next_u = &next_u;
                let done_u = &done_u;
                let direct_streamed = &direct_streamed;
                let partials_m = &partials_m;
                let uncached_files = &uncached_files;
                let files = &files;
                let stale_lut = &stale_lut;
                let union_comunas = &union_comunas;
                let union_roles = &union_roles;
                scope.spawn(move || {
                    let mut lf: HashMap<PeriodKey, u8> = HashMap::new();
                    let mut ld: HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>> = HashMap::new();
                    loop {
                        if cancel.load(Ordering::Relaxed) { break; }
                        let ui = next_u.fetch_add(1, Ordering::Relaxed);
                        if ui >= total_u { break; }
                        let fi = uncached_files[ui];
                        let path = &files[fi];
                        let fname = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        let mut stream_fn = |rdr: &mut dyn Read, ft: &'static str, per: Option<PeriodKey>| -> Result<(), String> {
                            for_each_line_fast(rdr, cancel, |trimmed| {
                                if trimmed.len() < 5 {
                                    return;
                                }
                                let Some(com) = parse_comuna_prefix(trimmed) else {
                                    return;
                                };
                                if (com as usize) >= stale_lut.len() || stale_lut[com as usize] == u16::MAX {
                                    return;
                                }
                                let _ = scan_reader_line(
                                    trimmed,
                                    ft,
                                    per,
                                    union_comunas,
                                    union_roles,
                                    &mut lf,
                                    &mut ld,
                                );
                            })
                        };
                        match visit_catastro_archive_streams(path, &fname, cancel, &mut stream_fn) {
                            Ok(()) => {
                                direct_streamed.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => {
                                if !cancel.load(Ordering::Relaxed) {
                                    let _ = tx.send(EtlProgress::Log(format!("  Aviso leyendo {fname}: {e}")));
                                }
                            }
                        }
                        let d = done_u.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = tx.send(EtlProgress::Stage {
                            label: format!("Leyendo historial SII en memoria ({d} de {total_u}): {fname}"),
                            frac: 0.25 + 0.35 * (d as f32 / total_u as f32),
                        });
                    }
                    if !ld.is_empty() {
                        partials_m.lock().unwrap().push((lf, ld));
                    }
                });
            }
        });

        if cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }

        // Distribuir los registros filtrados en memoria a cada comuna pendiente en O(N_kept) sin HashMaps temporales
        for (pf, pd) in partials_m.into_inner().unwrap_or_default() {
            for (pk, bucket) in pd {
                let fl = pf.get(&pk).copied().unwrap_or(0);
                for (rk, rec) in bucket {
                    let slot = stale_lut.get(rk.0 as usize).copied().unwrap_or(u16::MAX);
                    if (slot as usize) < direct_per_slot.len() {
                        let (ref mut dst_f, ref mut dst_d) = direct_per_slot[slot as usize];
                        *dst_f.entry(pk).or_insert(0) |= fl;
                        let dst_entry = dst_d.entry(pk).or_default().entry(rk).or_default();
                        merge_single_rec(dst_entry, rec);
                    }
                }
            }
        }
    }

    let _ = tx.send(EtlProgress::Log(format!(
        "Historial SII: {skipped} comuna(s) ya al día, {} por actualizar ({} archivos en caché rápida, {} leídos en directo).",
        stale_ctxs.len(),
        pack_hits.load(Ordering::Relaxed) + pack_built.load(Ordering::Relaxed),
        direct_streamed.load(Ordering::Relaxed)
    )));

    // Construir archivos de cada comuna pendiente en paralelo con handles y buffers reutilizables por hilo
    let total_s = stale_ctxs.len();
    let direct_slots_m: Vec<Mutex<Option<(HashMap<PeriodKey, u8>, HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>)>>> =
        direct_per_slot.into_iter().map(|x| Mutex::new(Some(x))).collect();
    let next_s = AtomicUsize::new(0);
    let done_s = AtomicUsize::new(0);
    let built_cnt = AtomicUsize::new(0);
    let s_workers = hw_threads.min(8).min(total_s.max(1)).max(1);

    std::thread::scope(|scope| {
        for _ in 0..s_workers {
            let next_s = &next_s;
            let done_s = &done_s;
            let built_cnt = &built_cnt;
            let stale_ctxs = &stale_ctxs;
            let direct_slots_m = &direct_slots_m;
            let packs = &packs;
            let by_comuna_blocks = &by_comuna_blocks;
            scope.spawn(move || {
                // Recursos persistentes por trabajador: 1 solo open() por archivo pack, cero reservas de 1 MB por bloque
                let mut open_packs: Vec<Option<File>> = (0..packs.len()).map(|_| None).collect();
                let mut gz_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                let mut line_buf: Vec<u8> = vec![0u8; 64 * 1024];
                let mut sorted_blocks: Vec<(usize, &ComunaPackEntry)> = Vec::with_capacity(160);

                loop {
                    if cancel.load(Ordering::Relaxed) { break; }
                    let si = next_s.fetch_add(1, Ordering::Relaxed);
                    if si >= total_s { break; }
                    let sctx = &stale_ctxs[si];
                    let ent = &active[sctx.ai];
                    let cdir = comunas_dir.join(&ent.key);
                    let roles_p = cdir.join("roles.rc2");
                    let cbin_p = cdir.join("catastro.cbin");
                    let fidx_p = cdir.join("catastro.fidx");
                    let meta_p = cdir.join("catastro.meta.json");

                    let (mut pf, mut data) = direct_slots_m[si]
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or_default();

                    if let Some(blocks) = by_comuna_blocks.get(&sctx.code) {
                        sorted_blocks.clear();
                        sorted_blocks.extend_from_slice(blocks);
                        sorted_blocks.sort_unstable_by_key(|&(pi, blk)| (pi, blk.offset));

                        for &(pi, blk) in &sorted_blocks {
                            let Some(ft) = str_to_ftype(&blk.ftype) else { continue };
                            let per = if blk.year > 0 { Some((blk.year, blk.sem)) } else { None };
                            if open_packs[pi].is_none() {
                                open_packs[pi] = File::open(&packs[pi].0).ok();
                            }
                            let Some(ref mut f) = open_packs[pi] else { continue };
                            if f.seek(std::io::SeekFrom::Start(blk.offset)).is_err() {
                                continue;
                            }
                            gz_buf.resize(blk.len as usize, 0);
                            if f.read_exact(&mut gz_buf).is_err() {
                                continue;
                            }
                            let _ = for_each_line_fast_reuse(
                                GzDecoder::new(std::io::Cursor::new(gz_buf.as_slice())),
                                &mut line_buf,
                                cancel,
                                |trimmed| {
                                    let _ = scan_reader_line(
                                        trimmed,
                                        ft,
                                        per,
                                        &sctx.allowed_com,
                                        &sctx.allowed_roles,
                                        &mut pf,
                                        &mut data,
                                    );
                                },
                            );
                        }
                    }

                    if !data.is_empty() {
                        if let Ok(nr) = write_catastro_v1_from_maps(&cbin_p, &pf, data) {
                            if nr > 0 {
                                let roles_sig = {
                                    use std::hash::{Hash, Hasher};
                                    let mut h = std::collections::hash_map::DefaultHasher::new();
                                    let (sz, mt) = crate::etl_sii::file_sig(&roles_p);
                                    sz.hash(&mut h);
                                    mt.hash(&mut h);
                                    h.finish()
                                };
                                let _ = crate::catastro::CatastroStore::build_and_save_comuna_fidx(
                                    &cbin_p,
                                    roles_sig,
                                    &sctx.prop_keys,
                                    &sctx.prop_areas,
                                    &sctx.prop_dirs,
                                    &fidx_p,
                                );
                                let sz = fs::metadata(&cbin_p).map(|m| m.len()).unwrap_or(0);
                                if let Ok(j) = serde_json::to_string(&CatastroManifest {
                                    sig: sctx.com_sig_hex.clone(),
                                    size: sz,
                                }) {
                                    let _ = fs::write(&meta_p, j);
                                }
                                built_cnt.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    let d = done_s.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = tx.send(EtlProgress::Stage {
                        label: format!("Guardando historial de {} ({d} de {total_s})", ent.name),
                        frac: 0.60 + 0.40 * (d as f32 / total_s.max(1) as f32),
                    });
                }
            });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    let nb = built_cnt.load(Ordering::Relaxed);
    let _ = tx.send(EtlProgress::Log(format!(
        "✓ Historial catastral listo: {skipped} comuna(s) conservadas y {nb} comuna(s) actualizada(s)."
    )));
    Ok(nb > 0)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SliceEntry {
    region: String,
    ftype: String,
    year: u16,
    sem: u8,
    slice_file: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileSliceManifest {
    sig: String,
    all_regions_indexed: bool,
    entries: Vec<SliceEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CatastroManifest {
    sig: String,
    size: u64,
}

fn file_sig_hash(path: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let meta = fs::metadata(path).ok();
    let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mt = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    name.hash(&mut h);
    sz.hash(&mut h);
    mt.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn catastro_build_sig(roles_bin: &Path, files: &[PathBuf]) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    file_sig_hash(roles_bin).hash(&mut h);
    for f in files {
        file_sig_hash(f).hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

#[inline]
fn parse_5_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 5 {
        return None;
    }
    let mut v = 0u32;
    for &b in &bytes[..5] {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as u32;
    }
    Some(v)
}

#[inline]
fn parse_comuna_prefix(bytes: &[u8]) -> Option<u32> {
    if let Some(c) = parse_5_digits(bytes) {
        return Some(c);
    }
    // Algunos archivos separados por '|' tienen comuna de 4 dígitos (ej. 7301|...)
    let mut v = 0u32;
    let mut digits = 0usize;
    for &b in bytes.iter().take(6) {
        if b.is_ascii_digit() {
            v = v * 10 + (b - b'0') as u32;
            digits += 1;
        } else if (b == b'|' || b == b'\t') && digits >= 4 {
            return Some(v);
        } else {
            return None;
        }
    }
    None
}

fn strip_crlf(buf: &[u8]) -> &[u8] {
    let mut end = buf.len();
    while end > 0 && (buf[end - 1] == b'\n' || buf[end - 1] == b'\r') {
        end -= 1;
    }
    &buf[..end]
}

#[inline]
fn parse_u64_bytes(bytes: &[u8]) -> u64 {
    let mut acc = 0u64;
    for &b in bytes {
        if b.is_ascii_digit() {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as u64);
        }
    }
    acc
}

#[inline]
fn parse_u64_chars(chars: &[char]) -> u64 {
    let mut acc = 0u64;
    for &ch in chars {
        if let Some(d) = ch.to_digit(10) {
            acc = acc.saturating_mul(10).saturating_add(d as u64);
        }
    }
    acc
}

fn decode_line_chars(raw: &[u8]) -> Vec<char> {
    match std::str::from_utf8(raw) {
        Ok(s) => s.chars().collect(),
        Err(_) => raw.iter().map(|&b| b as char).collect(),
    }
}

#[inline]
fn hash_bytes_u64(bytes: &[u8]) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn scan_reader_line(
    trimmed: &[u8],
    ftype: &'static str,
    period_hint: Option<PeriodKey>,
    allowed_comunas: &HashSet<u32>,
    allowed_roles: &HashSet<RoleKey>,
    periods_flags: &mut HashMap<PeriodKey, u8>,
    data: &mut HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
) -> usize {
    if trimmed.len() < 5 {
        return 0;
    }
    if let Some(com) = parse_comuna_prefix(trimmed) {
        if !allowed_comunas.is_empty() && !allowed_comunas.contains(&com) {
            return 0;
        }
    }

    if ftype == "RC" {
        // Fast-path ASCII cero asignaciones; ruta segura por índice de `char` para UTF-8 (ej. "º") o Latin-1 (ej. "Ñ")
        let (com, year, sem, aseo, direccion, man, pred, serie, cuota_trim, av_total, av_exento, anio_ex, ubic, dest) =
            if trimmed.is_ascii() {
                if trimmed.len() < 116 {
                    return 0;
                }
                let com = parse_u64_bytes(&trimmed[0..5]) as u32;
                if !allowed_comunas.contains(&com) {
                    return 0;
                }
                let year = parse_u64_bytes(&trimmed[5..9]) as u16;
                let sem = parse_u64_bytes(&trimmed[9..10]) as u8;
                if !(2010..=2035).contains(&year) || !(sem == 1 || sem == 2) {
                    return 0;
                }
                let man = parse_u64_bytes(&trimmed[57..62]) as u32;
                let pred = parse_u64_bytes(&trimmed[62..67]) as u32;
                if !allowed_roles.is_empty() && !allowed_roles.contains(&(com, man, pred)) {
                    return 0;
                }
                let aseo = trimmed[10].eq_ignore_ascii_case(&b'A');
                let dir_s = std::str::from_utf8(&trimmed[17..57]).unwrap_or("").trim().to_owned();
                let serie = trimmed[67].to_ascii_uppercase();
                let cuota_trim = parse_u64_bytes(&trimmed[68..81]);
                let av_total = parse_u64_bytes(&trimmed[81..96]);
                let av_exento = parse_u64_bytes(&trimmed[96..111]);
                let anio_ex = parse_u64_bytes(&trimmed[111..115]) as u16;
                let ubic = if trimmed[115] == b' ' { 0 } else { trimmed[115].to_ascii_uppercase() };
                let dest = if trimmed.len() >= 117 && trimmed[116] != b' ' {
                    trimmed[116].to_ascii_uppercase()
                } else {
                    0
                };
                (com, year, sem, aseo, dir_s, man, pred, serie, cuota_trim, av_total, av_exento, anio_ex, ubic, dest)
            } else {
                let chars = decode_line_chars(trimmed);
                if chars.len() < 116 {
                    return 0;
                }
                let com = parse_u64_chars(&chars[0..5]) as u32;
                if !allowed_comunas.contains(&com) {
                    return 0;
                }
                let year = parse_u64_chars(&chars[5..9]) as u16;
                let sem = parse_u64_chars(&chars[9..10]) as u8;
                if !(2010..=2035).contains(&year) || !(sem == 1 || sem == 2) {
                    return 0;
                }
                let man = parse_u64_chars(&chars[57..62]) as u32;
                let pred = parse_u64_chars(&chars[62..67]) as u32;
                if !allowed_roles.is_empty() && !allowed_roles.contains(&(com, man, pred)) {
                    return 0;
                }
                let aseo = chars[10].eq_ignore_ascii_case(&'A');
                let dir_s: String = chars[17..57].iter().collect::<String>().trim().to_owned();
                let serie = chars[67].is_ascii().then(|| (chars[67] as u8).to_ascii_uppercase()).unwrap_or(0);
                let cuota_trim = parse_u64_chars(&chars[68..81]);
                let av_total = parse_u64_chars(&chars[81..96]);
                let av_exento = parse_u64_chars(&chars[96..111]);
                let anio_ex = parse_u64_chars(&chars[111..115]) as u16;
                let ubic = if chars[115] != ' ' && chars[115].is_ascii() {
                    (chars[115] as u8).to_ascii_uppercase()
                } else {
                    0
                };
                let dest = if chars.len() >= 117 && chars[116] != ' ' && chars[116].is_ascii() {
                    (chars[116] as u8).to_ascii_uppercase()
                } else {
                    0
                };
                (com, year, sem, aseo, dir_s, man, pred, serie, cuota_trim, av_total, av_exento, anio_ex, ubic, dest)
            };

        let rkey = (com, man, pred);
        let pkey = (year, sem);
        *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_RC;
        let rec = data.entry(pkey).or_default().entry(rkey).or_default();
        if rec.serie == 0 { rec.serie = serie; }
        if rec.direccion.is_empty() && !direccion.is_empty() { rec.direccion = direccion; }
        if rec.ubicacion == 0 { rec.ubicacion = ubic; }
        if rec.destino == 0 { rec.destino = dest; }
        if rec.avaluo_total == 0 && av_total > 0 { rec.avaluo_total = av_total; }
        if rec.avaluo_exento == 0 && av_exento > 0 { rec.avaluo_exento = av_exento; }
        if cuota_trim > 0 {
            rec.cuota_trimestral = cuota_trim;
            if rec.contrib_semestral == 0 {
                rec.contrib_semestral = cuota_trim * 2;
            }
        }
        if anio_ex > 0 {
            rec.anio_termino_exencion = anio_ex;
            if anio_ex == 2055 {
                rec.flags |= SNAP_FLAG_EXENCION_INDEF;
            }
        }
        if aseo { rec.flags |= SNAP_FLAG_ASEO; }
        rec.flags |= SNAP_FLAG_ROL_COBRO;
        return 1;
    }

    let Some(pkey) = period_hint else { return 0 };
    // Separación de columnas directamente sobre `&[u8]` en pila (cero `String` ni `Vec<&str>` por fila!)
    let sep = if memchr::memchr(b'|', trimmed).is_some() { b'|' } else { b'\t' };
    let mut cols: [&[u8]; 24] = [&[]; 24];
    let mut ncols = 0usize;
    let mut start = 0usize;
    while ncols < 23 {
        if let Some(rel) = memchr::memchr(sep, &trimmed[start..]) {
            cols[ncols] = &trimmed[start..start + rel];
            ncols += 1;
            start += rel + 1;
        } else {
            break;
        }
    }
    cols[ncols] = &trimmed[start..];
    ncols += 1;

    if ncols < 8 {
        return 0;
    }
    let com = parse_u64_bytes(cols[0]) as u32;
    if !allowed_comunas.contains(&com) {
        return 0;
    }
    let man = parse_u64_bytes(cols[1]) as u32;
    let pred = parse_u64_bytes(cols[2]) as u32;
    let rkey = (com, man, pred);
    if !allowed_roles.is_empty() && !allowed_roles.contains(&rkey) {
        return 0;
    }
    let mut kept = 0usize;

    match ftype {
        "A" => {
            *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_A;
            let rec = data.entry(pkey).or_default().entry(rkey).or_default();
            rec.serie = b'A';
            rec.direccion = decode_latin1_or_utf8(trim_ascii_bytes(cols[3]));
            rec.avaluo_total = parse_u64_bytes(cols[4]);
            rec.contrib_semestral = parse_u64_bytes(cols[5]);
            if rec.cuota_trimestral == 0 && rec.contrib_semestral > 0 {
                rec.cuota_trimestral = rec.contrib_semestral / 2;
            }
            rec.destino = trim_ascii_bytes(cols[6]).first().copied().unwrap_or(0).to_ascii_uppercase();
            rec.avaluo_exento = parse_u64_bytes(cols[7]);
            rec.ubicacion = if ncols > 8 {
                trim_ascii_bytes(cols[8]).first().copied().unwrap_or(b'R').to_ascii_uppercase()
            } else {
                b'R'
            };
            rec.flags |= SNAP_FLAG_DETALLE;
            kept += 1;
        }
        "AL" if ncols >= 10 => {
            let soil_ha = parse_soil_ha_bytes(cols[4]);
            let soil_cod = code2_bytes(cols[3]);
            let c_sup = parse_surface_bytes(cols[8]);
            let c_mat = code2_bytes(cols[6]);
            let has_s = soil_ha > 0.0 && soil_cod != *b"  ";
            let has_c = c_sup > 0.0;
            if !has_s && !has_c {
                return 0;
            }
            *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_A;
            let rec = data.entry(pkey).or_default().entry(rkey).or_default();
            if rec.serie == 0 { rec.serie = b'A'; }
            if rec.ubicacion == 0 { rec.ubicacion = b'R'; }
            rec.flags |= SNAP_FLAG_DETALLE;
            if has_s {
                rec.soils.push(SoilLine { codigo: soil_cod, superficie_ha: soil_ha });
                rec.terreno_m2 = rec.soils.iter().map(|s| s.superficie_ha as f64).sum::<f64>() * 10_000.0;
                kept += 1;
            }
            if has_c {
                rec.constructions.push(ConstLine {
                    linea: parse_u64_bytes(cols[5]) as u16,
                    material: c_mat,
                    calidad: parse_u64_bytes(cols[7]) as u8,
                    anio: 0,
                    superficie: c_sup,
                    destino: trim_ascii_bytes(cols[9]).first().copied().unwrap_or(0).to_ascii_uppercase(),
                    condicion: if ncols > 10 { code2_bytes(cols[10]) } else { *b"  " },
                    pisos: if ncols > 11 { parse_u64_bytes(cols[11]) as u8 } else { 0 },
                    es_m3: is_m3_mat(c_mat),
                });
                kept += 1;
            }
        }
        "N" if ncols >= 15 => {
            *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_N;
            let rec = data.entry(pkey).or_default().entry(rkey).or_default();
            rec.serie = b'N';
            rec.direccion = decode_latin1_or_utf8(trim_ascii_bytes(cols[3]));
            rec.avaluo_total = parse_u64_bytes(cols[4]);
            rec.contrib_semestral = parse_u64_bytes(cols[5]);
            if rec.cuota_trimestral == 0 && rec.contrib_semestral > 0 {
                rec.cuota_trimestral = rec.contrib_semestral / 2;
            }
            rec.destino = trim_ascii_bytes(cols[6]).first().copied().unwrap_or(0).to_ascii_uppercase();
            rec.avaluo_exento = parse_u64_bytes(cols[7]);
            rec.bc1 = fmt_rol_bytes(cols[8], cols[9], cols[10]);
            rec.bc2 = fmt_rol_bytes(cols[11], cols[12], cols[13]);
            rec.terreno_m2 = parse_surface_bytes(cols[14]) as f64;
            rec.ubicacion = if ncols > 15 {
                trim_ascii_bytes(cols[15]).first().copied().unwrap_or(b'U').to_ascii_uppercase()
            } else {
                b'U'
            };
            if ncols >= 19 {
                rec.padre = fmt_rol_bytes(cols[16], cols[17], cols[18]);
            }
            rec.flags |= SNAP_FLAG_DETALLE;
            kept += 1;
        }
        "NL" if ncols >= 9 => {
            let c_sup = parse_surface_bytes(cols[7]);
            if c_sup <= 0.0 {
                return 0;
            }
            let c_mat = code2_bytes(cols[4]);
            *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_N;
            let rec = data.entry(pkey).or_default().entry(rkey).or_default();
            if rec.serie == 0 { rec.serie = b'N'; }
            if rec.ubicacion == 0 { rec.ubicacion = b'U'; }
            rec.flags |= SNAP_FLAG_DETALLE;
            rec.constructions.push(ConstLine {
                linea: parse_u64_bytes(cols[3]) as u16,
                material: c_mat,
                calidad: parse_u64_bytes(cols[5]) as u8,
                anio: parse_u64_bytes(cols[6]) as u16,
                superficie: c_sup,
                destino: trim_ascii_bytes(cols[8]).first().copied().unwrap_or(0).to_ascii_uppercase(),
                condicion: if ncols > 9 { code2_bytes(cols[9]) } else { *b"  " },
                pisos: if ncols > 10 { parse_u64_bytes(cols[10]) as u8 } else { 0 },
                es_m3: is_m3_mat(c_mat),
            });
            kept += 1;
        }
        _ => {}
    }
    kept
}

fn scan_reader(
    reader: impl Read,
    ftype: &'static str,
    period_hint: Option<PeriodKey>,
    allowed_comunas: &HashSet<u32>,
    allowed_roles: &HashSet<RoleKey>,
    periods_flags: &mut HashMap<PeriodKey, u8>,
    data: &mut HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
) -> usize {
    let cancel = AtomicBool::new(false);
    let mut kept = 0usize;
    let _ = for_each_line_fast(reader, &cancel, |trimmed| {
        kept += scan_reader_line(
            trimmed,
            ftype,
            period_hint,
            allowed_comunas,
            allowed_roles,
            periods_flags,
            data,
        );
    });
    kept
}

/// En una sola pasada sobre el archivo nacional, particiona en 16 recortes regionales `.gz`
/// (uno por región de Chile) Y procesa al mismo tiempo las filas de las comunas activas.
fn partition_and_scan_reader(
    reader: impl Read,
    slice_dir: &Path,
    entry_idx: usize,
    ftype: &'static str,
    period_hint: Option<PeriodKey>,
    allowed_comunas: &HashSet<u32>,
    allowed_roles: &HashSet<RoleKey>,
    periods_flags: &mut HashMap<PeriodKey, u8>,
    data: &mut HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
    cancel: &AtomicBool,
) -> (usize, Vec<SliceEntry>) {
    let mut br = BufReader::with_capacity(1 << 20, reader);
    let mut line_buf = Vec::with_capacity(512);
    let mut kept = 0usize;
    let mut writers: Vec<Option<(String, BufWriter<GzEncoder<File>>)>> = (0..REGIONS.len()).map(|_| None).collect();
    let (py, ps) = period_hint.unwrap_or((0, 0));

    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        line_buf.clear();
        match br.read_until(b'\n', &mut line_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = strip_crlf(&line_buf);
        if trimmed.len() < 5 {
            continue;
        }
        // Determinar región por código de comuna SII para particionar en disco
        if let Some(com) = parse_comuna_prefix(trimmed) {
            let reg = region_for_comuna(com, "");
            let ri = reg.order;
            if writers[ri].is_none() {
                let sfile = format!("{}_{}_{ftype}_{py}_{ps}.gz", reg.roman, entry_idx);
                let spath = slice_dir.join(&sfile);
                if let Ok(f) = File::create(&spath) {
                    let enc = GzEncoder::new(f, Compression::fast());
                    writers[ri] = Some((sfile, BufWriter::with_capacity(64 * 1024, enc)));
                }
            }
            if let Some((_, ref mut w)) = writers[ri] {
                let _ = w.write_all(trimmed);
                let _ = w.write_all(b"\n");
            }
            // Solo decodificar/cargar si la comuna está en el roles.bin actual
            if allowed_comunas.contains(&com) {
                kept += scan_reader_line(
                    trimmed,
                    ftype,
                    period_hint,
                    allowed_comunas,
                    allowed_roles,
                    periods_flags,
                    data,
                );
            }
        }
    }

    let mut entries = Vec::new();
    for (ri, slot) in writers.into_iter().enumerate() {
        if let Some((sfile, mut w)) = slot {
            let _ = w.flush();
            if let Ok(enc) = w.into_inner() {
                let _ = enc.finish();
            }
            entries.push(SliceEntry {
                region: REGIONS[ri].roman.to_owned(),
                ftype: ftype.to_owned(),
                year: py,
                sem: ps,
                slice_file: sfile,
            });
        }
    }
    (kept, entries)
}

fn str_to_ftype(s: &str) -> Option<&'static str> {
    match s {
        "A" => Some("A"),
        "AL" => Some("AL"),
        "N" => Some("N"),
        "NL" => Some("NL"),
        "RC" => Some("RC"),
        _ => None,
    }
}

#[inline]
fn merge_single_rec(entry: &mut SnapshotRec, rec: SnapshotRec) {
    if entry.serie == 0 && rec.serie != 0 { entry.serie = rec.serie; }
    if entry.direccion.is_empty() && !rec.direccion.is_empty() { entry.direccion = rec.direccion; }
    if entry.ubicacion == 0 && rec.ubicacion != 0 { entry.ubicacion = rec.ubicacion; }
    if entry.destino == 0 && rec.destino != 0 { entry.destino = rec.destino; }
    if rec.avaluo_total > 0 && (entry.avaluo_total == 0 || (rec.flags & SNAP_FLAG_DETALLE) != 0) {
        entry.avaluo_total = rec.avaluo_total;
    }
    if rec.avaluo_exento > 0 && (entry.avaluo_exento == 0 || (rec.flags & SNAP_FLAG_DETALLE) != 0) {
        entry.avaluo_exento = rec.avaluo_exento;
    }
    if rec.contrib_semestral > 0 && (entry.contrib_semestral == 0 || (rec.flags & SNAP_FLAG_DETALLE) != 0) {
        entry.contrib_semestral = rec.contrib_semestral;
    }
    if rec.cuota_trimestral > 0 && (entry.cuota_trimestral == 0 || (rec.flags & SNAP_FLAG_ROL_COBRO) != 0) {
        entry.cuota_trimestral = rec.cuota_trimestral;
    }
    if rec.anio_termino_exencion > 0 { entry.anio_termino_exencion = rec.anio_termino_exencion; }
    if !rec.bc1.is_empty() && entry.bc1.is_empty() { entry.bc1 = rec.bc1; }
    if !rec.bc2.is_empty() && entry.bc2.is_empty() { entry.bc2 = rec.bc2; }
    if !rec.padre.is_empty() && entry.padre.is_empty() { entry.padre = rec.padre; }
    if !rec.constructions.is_empty() { entry.constructions.extend(rec.constructions); }
    if !rec.soils.is_empty() { entry.soils.extend(rec.soils); }
    if rec.terreno_m2 > 0.0 && (entry.terreno_m2 == 0.0 || !entry.soils.is_empty()) {
        entry.terreno_m2 = rec.terreno_m2;
    }
    entry.flags |= rec.flags;
}

fn merge_catastro_maps(
    dst_flags: &mut HashMap<PeriodKey, u8>,
    dst_data: &mut HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
    src_flags: HashMap<PeriodKey, u8>,
    src_data: HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
) {
    for (pk, fl) in src_flags {
        *dst_flags.entry(pk).or_insert(0) |= fl;
    }
    for (pk, bucket) in src_data {
        let dst_b = dst_data.entry(pk).or_default();
        for (rk, rec) in bucket {
            let entry = dst_b.entry(rk).or_default();
            merge_single_rec(entry, rec);
        }
    }
}

#[derive(Default)]
struct Arena {
    buf: Vec<u8>,
    map: HashMap<String, (u32, u32)>,
}

impl Arena {
    fn add(&mut self, s: &str) -> (u32, u32) {
        if s.is_empty() {
            return (0, 0);
        }
        if let Some(&hit) = self.map.get(s) {
            return hit;
        }
        let off = self.buf.len() as u32;
        let len = s.len() as u32;
        self.buf.extend_from_slice(s.as_bytes());
        self.map.insert(s.to_owned(), (off, len));
        (off, len)
    }
}

pub fn count_raw_catastro_files(catastros_dir: &Path) -> usize {
    let mut files = Vec::new();
    collect_files(catastros_dir, &mut files);
    files.len()
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else if p.is_file() {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') {
                continue;
            }
            if name.ends_with(".zip") || name.ends_with(".gz") || name.ends_with(".txt") || name.ends_with(".dat") || name.ends_with(".csv") {
                out.push(p);
            }
        }
    }
}

/// Procesa en paralelo los archivos catastrales en `catastros_dir` usando caché por recortes
/// regionales (`slices_cache_dir`) y escribe `catastro.bin` (`CATASTV1`).
pub fn build_catastro_bin_from_raw(
    catastros_dir: &Path,
    roles_bin: &Path,
    output_bin: &Path,
    slices_cache_dir: &Path,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }
    let mut files = Vec::new();
    collect_files(catastros_dir, &mut files);
    files.sort();
    if files.is_empty() {
        return Ok(false);
    }

    let build_sig = catastro_build_sig(roles_bin, &files);
    let manifest_p = output_bin.parent().unwrap_or(Path::new(".")).join(".catastro_manifest.json");
    if !force && output_bin.exists() {
        if let Ok(raw) = fs::read_to_string(&manifest_p) {
            if let Ok(mf) = serde_json::from_str::<CatastroManifest>(&raw) {
                let cur_sz = fs::metadata(output_bin).map(|m| m.len()).unwrap_or(0);
                if mf.sig == build_sig && mf.size == cur_sz {
                    let _ = tx.send(EtlProgress::Log("catastro.bin ya está al día (caché exacto).".into()));
                    return Ok(false);
                }
            }
        }
    }

    let _ = fs::create_dir_all(slices_cache_dir);
    let ds = crate::data::Dataset::load(roles_bin)?;
    let mut allowed_comunas = HashSet::new();
    let mut allowed_roles = HashSet::new();
    let mut active_regions: BTreeSet<String> = BTreeSet::new();
    for p in &ds.props {
        let com = &ds.comunas[p.comuna_idx as usize];
        let cc = com.code;
        allowed_comunas.insert(cc);
        allowed_roles.insert((cc, p.manzana, p.predio));
        active_regions.insert(region_for_comuna(cc, &com.name).roman.to_owned());
    }

    let total = files.len();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(6)
        .min(total);
    let next_idx = AtomicUsize::new(0);
    let done_cnt = AtomicUsize::new(0);
    let sliced_hits = AtomicUsize::new(0);
    let full_scans = AtomicUsize::new(0);
    let manifests_out: Mutex<Vec<(PathBuf, FileSliceManifest)>> = Mutex::new(Vec::new());

    // === FASE 1: Particionado en streaming O(1) RAM (solo archivos aún no indexados) ===
    std::thread::scope(|scope| {
        for _ in 0..workers.min(4) {
            let next_idx = &next_idx;
            let done_cnt = &done_cnt;
            let sliced_hits = &sliced_hits;
            let full_scans = &full_scans;
            let manifests_out = &manifests_out;
            let files = &files;
            scope.spawn(move || {
                let empty_com: HashSet<u32> = HashSet::new();
                let empty_roles: HashSet<RoleKey> = HashSet::new();
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let fi = next_idx.fetch_add(1, Ordering::Relaxed);
                    if fi >= total {
                        break;
                    }
                    let path = &files[fi];
                    let fname = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let fsig = file_sig_hash(path);
                    let sdir = slices_cache_dir.join(&fsig);
                    let smanifest_p = sdir.join("manifest.json");

                    let cached_mf: Option<FileSliceManifest> = if !force {
                        fs::read_to_string(&smanifest_p)
                            .ok()
                            .and_then(|s| serde_json::from_str::<FileSliceManifest>(&s).ok())
                            .filter(|m| m.sig == fsig && m.all_regions_indexed)
                    } else {
                        None
                    };

                    if let Some(mf) = cached_mf {
                        sliced_hits.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut g) = manifests_out.lock() {
                            g.push((sdir, mf));
                        }
                    } else {
                        full_scans.fetch_add(1, Ordering::Relaxed);
                        let _ = fs::remove_dir_all(&sdir);
                        let _ = fs::create_dir_all(&sdir);
                        let mut all_entries: Vec<SliceEntry> = Vec::new();
                        let low = fname.to_ascii_lowercase();
                        let mut e_idx = 0usize;
                        let mut dummy_flags = HashMap::new();
                        let mut dummy_data = HashMap::new();

                        // Particionar a 16 .gz regionales en streaming sin cargar datos en RAM
                        let mut part_stream = |rdr: &mut dyn Read, ft: &'static str, per: Option<PeriodKey>| {
                            let (_k, ents) = partition_and_scan_reader(
                                rdr, &sdir, e_idx, ft, per, &empty_com, &empty_roles,
                                &mut dummy_flags, &mut dummy_data, cancel,
                            );
                            all_entries.extend(ents);
                            e_idx += 1;
                            dummy_flags.clear();
                            dummy_data.clear();
                        };

                        if low.ends_with(".zip") {
                            if let Ok(f) = File::open(path) {
                                if let Ok(mut z) = ZipArchive::new(f) {
                                    for i in 0..z.len() {
                                        if cancel.load(Ordering::Relaxed) { break; }
                                        let Ok(mut zf) = z.by_index(i) else { continue };
                                        let inner = zf.name().to_owned();
                                        let inner_low = inner.to_ascii_lowercase();
                                        if inner_low.ends_with(".zip") {
                                            let mut bytes = Vec::new();
                                            if zf.read_to_end(&mut bytes).is_ok() {
                                                if let Ok(mut nz) = ZipArchive::new(std::io::Cursor::new(bytes)) {
                                                    for j in 0..nz.len() {
                                                        if cancel.load(Ordering::Relaxed) { break; }
                                                        let Ok(mut nzf) = nz.by_index(j) else { continue };
                                                        let n_inner = nzf.name().to_owned();
                                                        if let Some(ft) = classify_name(&n_inner) {
                                                            let per = detect_period(&format!("{fname}/{inner}/{n_inner}"));
                                                            if n_inner.to_ascii_lowercase().ends_with(".gz") {
                                                                let mut gz = GzDecoder::new(&mut nzf);
                                                                part_stream(&mut gz, ft, per);
                                                            } else {
                                                                part_stream(&mut nzf, ft, per);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        } else if let Some(ft) = classify_name(&inner) {
                                            let per = detect_period(&format!("{fname}/{inner}"));
                                            if inner_low.ends_with(".gz") {
                                                let mut gz = GzDecoder::new(&mut zf);
                                                part_stream(&mut gz, ft, per);
                                            } else {
                                                part_stream(&mut zf, ft, per);
                                            }
                                        }
                                    }
                                }
                            }
                        } else if low.ends_with(".gz") {
                            if let Some(ft) = classify_name(&fname) {
                                if let Ok(f) = File::open(path) {
                                    let per = detect_period(&fname);
                                    let mut gz = GzDecoder::new(f);
                                    part_stream(&mut gz, ft, per);
                                }
                            }
                        } else if let Some(ft) = classify_name(&fname) {
                            if let Ok(mut f) = File::open(path) {
                                let per = detect_period(&fname);
                                part_stream(&mut f, ft, per);
                            }
                        }

                        if !cancel.load(Ordering::Relaxed) {
                            let mf = FileSliceManifest {
                                sig: fsig,
                                all_regions_indexed: true,
                                entries: all_entries,
                            };
                            if let Ok(j) = serde_json::to_string(&mf) {
                                let _ = fs::write(&smanifest_p, j);
                            }
                            if let Ok(mut g) = manifests_out.lock() {
                                g.push((sdir, mf));
                            }
                            let _ = tx.send(EtlProgress::Log(format!(
                                "  Catastro {fname}: indexado por región para futuras cargas."
                            )));
                        }
                    }

                    let done = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = tx.send(EtlProgress::Stage {
                        label: format!("Indexando Catastro ({done}/{total}): {fname}"),
                        frac: 0.45 * (done as f32 / total as f32),
                    });
                }
            });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Operación cancelada por el usuario.".into());
    }

    let manifests = manifests_out.into_inner().unwrap_or_default();
    let _ = tx.send(EtlProgress::Log(format!(
        "Catastro caché: {} archivo(s) desde recorte regional, {} indexado(s) desde cero.",
        sliced_hits.load(Ordering::Relaxed),
        full_scans.load(Ordering::Relaxed)
    )));

    // Pre-escanear todos los periodos presentes en los recortes activos (sin cargar registros)
    let mut periods_flags: HashMap<PeriodKey, u8> = HashMap::new();
    for (_sdir, mf) in &manifests {
        for ent in &mf.entries {
            if !active_regions.contains(&ent.region) {
                continue;
            }
            if ent.year > 0 {
                let fl = match ent.ftype.as_str() {
                    "A" | "AL" => PERIOD_FLAG_A,
                    "N" | "NL" => PERIOD_FLAG_N,
                    "RC" => PERIOD_FLAG_RC,
                    _ => 0,
                };
                *periods_flags.entry((ent.year, ent.sem)).or_insert(0) |= fl;
            }
        }
    }

    // === FASE 2: Ensamblado por lotes regionales en orden estricto de código SII ===
    // Esto garantiza `roles_idx` ordenado globalmente con pico de RAM O(1 región).
    const ORDERED_BATCHES: &[&[&str]] = &[
        &["XV", "I"],
        &["II"],
        &["III"],
        &["IV"],
        &["V"],
        &["VI"],
        &["VII"],
        &["XVI", "VIII"],
        &["IX"],
        &["XIV", "X"],
        &["XI"],
        &["XII"],
        &["RM"],
    ];
    let active_batches: Vec<&[&str]> = ORDERED_BATCHES
        .iter()
        .copied()
        .filter(|b| b.iter().any(|r| active_regions.contains(*r)))
        .collect();
    if active_batches.is_empty() {
        return Err("No hubo regiones activas para cruzar Catastro.".into());
    }

    let tmp_dir = std::env::temp_dir().join(format!("visor_cat_stream_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("{e}"))?;
    let snaps_tmp_p = tmp_dir.join("snaps.tmp");
    let consts_tmp_p = tmp_dir.join("consts.tmp");
    let soils_tmp_p = tmp_dir.join("soils.tmp");

    let mut snaps_w = BufWriter::with_capacity(1 << 20, File::create(&snaps_tmp_p).map_err(|e| format!("{e}"))?);
    let mut consts_w = BufWriter::with_capacity(512 * 1024, File::create(&consts_tmp_p).map_err(|e| format!("{e}"))?);
    let mut soils_w = BufWriter::with_capacity(512 * 1024, File::create(&soils_tmp_p).map_err(|e| format!("{e}"))?);

    let mut arena = Arena::default();
    let mut const_pool: HashMap<u64, u32> = HashMap::new();
    let mut soil_pool: HashMap<u64, u32> = HashMap::new();
    let mut roles_idx_buf = Vec::<u8>::with_capacity(allowed_roles.len() * 20);
    let mut num_roles = 0u32;
    let mut num_snaps = 0u32;
    let mut num_consts = 0u32;
    let mut num_soils = 0u32;

    let mut sorted_periods: Vec<PeriodKey> = periods_flags.keys().copied().collect();
    sorted_periods.sort();
    let mut p_to_idx: HashMap<PeriodKey, u16> = sorted_periods
        .iter()
        .enumerate()
        .map(|(i, &p)| (p, i as u16))
        .collect();

    let n_batches = active_batches.len();
    for (bi, batch_regs) in active_batches.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err("Operación cancelada por el usuario.".into());
        }
        let _ = tx.send(EtlProgress::Stage {
            label: format!("Ensamblando Catastro ({}/{n_batches}): {}", bi + 1, batch_regs.join("+")),
            frac: 0.45 + 0.48 * ((bi as f32) / (n_batches as f32)),
        });

        let slice_jobs: Vec<(PathBuf, &'static str, Option<PeriodKey>)> = manifests
            .iter()
            .flat_map(|(sdir, mf)| {
                mf.entries.iter().filter_map(move |ent| {
                    if !batch_regs.contains(&ent.region.as_str()) {
                        return None;
                    }
                    let ft = str_to_ftype(&ent.ftype)?;
                    let per = if ent.year > 0 { Some((ent.year, ent.sem)) } else { None };
                    Some((sdir.join(&ent.slice_file), ft, per))
                })
            })
            .collect();

        if slice_jobs.is_empty() {
            continue;
        }

        let job_idx = AtomicUsize::new(0);
        let b_partials: Mutex<Vec<(HashMap<PeriodKey, u8>, HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>)>> =
            Mutex::new(Vec::new());
        let b_workers = workers.min(slice_jobs.len()).max(1);
        std::thread::scope(|scope| {
            for _ in 0..b_workers {
                let job_idx = &job_idx;
                let slice_jobs = &slice_jobs;
                let b_partials = &b_partials;
                let allowed_comunas = &allowed_comunas;
                let allowed_roles = &allowed_roles;
                scope.spawn(move || {
                    let mut lf: HashMap<PeriodKey, u8> = HashMap::new();
                    let mut ld: HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>> = HashMap::new();
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let ji = job_idx.fetch_add(1, Ordering::Relaxed);
                        if ji >= slice_jobs.len() {
                            break;
                        }
                        let (ref spath, ft, per) = slice_jobs[ji];
                        if let Ok(f) = File::open(spath) {
                            let _ = scan_reader(
                                GzDecoder::new(f),
                                ft,
                                per,
                                allowed_comunas,
                                allowed_roles,
                                &mut lf,
                                &mut ld,
                            );
                        }
                    }
                    if !ld.is_empty() {
                        if let Ok(mut g) = b_partials.lock() {
                            g.push((lf, ld));
                        }
                    }
                });
            }
        });

        let mut b_flags: HashMap<PeriodKey, u8> = HashMap::new();
        let mut b_data: HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>> = HashMap::new();
        for (lf, ld) in b_partials.into_inner().unwrap_or_default() {
            merge_catastro_maps(&mut b_flags, &mut b_data, lf, ld);
        }
        // Registrar periodos que solo venían dentro de archivos RC sin periodo en nombre
        for (pk, fl) in b_flags {
            *periods_flags.entry(pk).or_insert(0) |= fl;
            if !p_to_idx.contains_key(&pk) {
                sorted_periods.push(pk);
                sorted_periods.sort();
                p_to_idx = sorted_periods.iter().enumerate().map(|(i, &p)| (p, i as u16)).collect();
            }
        }
        if b_data.is_empty() {
            continue;
        }

        let mut by_role: HashMap<RoleKey, Vec<(u16, SnapshotRec)>> = HashMap::new();
        for (pk, bucket) in b_data {
            let pi = p_to_idx.get(&pk).copied().unwrap_or(0);
            for (rk, rec) in bucket {
                by_role.entry(rk).or_default().push((pi, rec));
            }
        }
        let mut sorted_roles: Vec<RoleKey> = by_role.keys().copied().collect();
        sorted_roles.sort_unstable();

        for rk in sorted_roles {
            let Some(mut entries) = by_role.remove(&rk) else { continue };
            entries.sort_by_key(|&(pi, _)| pi);
            let snap_start = num_snaps;
            let entries_len = entries.len();

            for (pi, mut rec) in entries {
                let mut c_m2 = 0.0_f64;
                let mut c_m3 = 0.0_f64;
                let const_count = rec.constructions.len();
                let const_start = if const_count > 0 {
                    rec.constructions.sort_by_key(|x| (x.linea, x.destino, x.material));
                    let mut cb = Vec::with_capacity(const_count * 16);
                    for cl in &rec.constructions {
                        cb.extend_from_slice(&cl.to_bytes());
                        if cl.es_m3 != 0 {
                            c_m3 += cl.superficie as f64;
                        } else {
                            c_m2 += cl.superficie as f64;
                        }
                    }
                    let ch = hash_bytes_u64(&cb) ^ ((const_count as u64) << 48);
                    if let Some(&hit) = const_pool.get(&ch) {
                        hit
                    } else {
                        let start = num_consts;
                        consts_w.write_all(&cb).map_err(|e| format!("{e}"))?;
                        if const_pool.len() < 500_000 {
                            const_pool.insert(ch, start);
                        }
                        num_consts += const_count as u32;
                        start
                    }
                } else {
                    0
                };

                let soil_count = rec.soils.len();
                let soil_start = if soil_count > 0 {
                    rec.soils.sort_by_key(|x| x.codigo);
                    let mut sb = Vec::with_capacity(soil_count * 8);
                    for sl in &rec.soils {
                        sb.extend_from_slice(&sl.to_bytes());
                    }
                    let sh = hash_bytes_u64(&sb) ^ ((soil_count as u64) << 48);
                    if let Some(&hit) = soil_pool.get(&sh) {
                        hit
                    } else {
                        let start = num_soils;
                        soils_w.write_all(&sb).map_err(|e| format!("{e}"))?;
                        if soil_pool.len() < 300_000 {
                            soil_pool.insert(sh, start);
                        }
                        num_soils += soil_count as u32;
                        start
                    }
                } else {
                    0
                };

                let (dir_off, dir_len) = arena.add(&rec.direccion);
                let (bc1_off, bc1_len) = arena.add(&rec.bc1);
                let (bc2_off, bc2_len) = arena.add(&rec.bc2);
                let (pad_off, pad_len) = arena.add(&rec.padre);

                let mut s = [0u8; 96];
                s[0..8].copy_from_slice(&rec.avaluo_total.to_le_bytes());
                s[8..16].copy_from_slice(&rec.avaluo_exento.to_le_bytes());
                s[16..24].copy_from_slice(&rec.contrib_semestral.to_le_bytes());
                s[24..32].copy_from_slice(&rec.cuota_trimestral.to_le_bytes());
                s[32..40].copy_from_slice(&rec.terreno_m2.max(0.0).to_le_bytes());
                s[40..44].copy_from_slice(&(c_m2 as f32).to_le_bytes());
                s[44..48].copy_from_slice(&(c_m3 as f32).to_le_bytes());
                s[48..52].copy_from_slice(&const_start.to_le_bytes());
                s[52..56].copy_from_slice(&soil_start.to_le_bytes());
                s[56..60].copy_from_slice(&dir_off.to_le_bytes());
                s[60..64].copy_from_slice(&bc1_off.to_le_bytes());
                s[64..68].copy_from_slice(&bc2_off.to_le_bytes());
                s[68..72].copy_from_slice(&pad_off.to_le_bytes());
                s[72..74].copy_from_slice(&(const_count.min(65535) as u16).to_le_bytes());
                s[74..76].copy_from_slice(&(soil_count.min(65535) as u16).to_le_bytes());
                s[76..78].copy_from_slice(&pi.to_le_bytes());
                s[78..80].copy_from_slice(&rec.anio_termino_exencion.to_le_bytes());
                s[80..82].copy_from_slice(&(dir_len.min(65535) as u16).to_le_bytes());
                s[82] = bc1_len.min(255) as u8;
                s[83] = bc2_len.min(255) as u8;
                s[84] = pad_len.min(255) as u8;
                s[85] = rec.serie;
                s[86] = rec.ubicacion;
                s[87] = rec.destino;
                s[88] = rec.flags;
                snaps_w.write_all(&s).map_err(|e| format!("{e}"))?;
                num_snaps += 1;
            }

            roles_idx_buf.extend_from_slice(&rk.0.to_le_bytes());
            roles_idx_buf.extend_from_slice(&rk.1.to_le_bytes());
            roles_idx_buf.extend_from_slice(&rk.2.to_le_bytes());
            roles_idx_buf.extend_from_slice(&snap_start.to_le_bytes());
            roles_idx_buf.extend_from_slice(&(entries_len.min(65535) as u16).to_le_bytes());
            roles_idx_buf.extend_from_slice(&0u16.to_le_bytes());
            num_roles += 1;
        }
    }

    snaps_w.flush().map_err(|e| format!("{e}"))?;
    consts_w.flush().map_err(|e| format!("{e}"))?;
    soils_w.flush().map_err(|e| format!("{e}"))?;
    drop(snaps_w);
    drop(consts_w);
    drop(soils_w);

    if num_roles == 0 {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err("No hubo coincidencias catastrales para las comunas seleccionadas.".into());
    }

    let mut periods_buf = Vec::with_capacity(sorted_periods.len() * 4);
    for pk in &sorted_periods {
        periods_buf.extend_from_slice(&pk.0.to_le_bytes());
        periods_buf.push(pk.1);
        periods_buf.push(*periods_flags.get(pk).unwrap_or(&0));
    }

    let snaps_len = fs::metadata(&snaps_tmp_p).map(|m| m.len()).unwrap_or(0);
    let consts_len = fs::metadata(&consts_tmp_p).map(|m| m.len()).unwrap_or(0);
    let soils_len = fs::metadata(&soils_tmp_p).map(|m| m.len()).unwrap_or(0);

    let periods_off = 96u64;
    let roles_off = periods_off + periods_buf.len() as u64;
    let snaps_off = roles_off + roles_idx_buf.len() as u64;
    let consts_off = snaps_off + snaps_len;
    let soils_off = consts_off + consts_len;
    let strings_off = soils_off + soils_len;

    if let Some(parent) = output_bin.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = output_bin.with_extension("bin.tmp");
    {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp).map_err(|e| format!("{e}"))?);
        w.write_all(b"CATASTV1").map_err(|e| format!("{e}"))?;
        w.write_all(&1u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(sorted_periods.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_roles.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_snaps.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_consts.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_soils.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(arena.buf.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&periods_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&roles_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&snaps_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&consts_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&soils_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&strings_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&[0u8; 12]).map_err(|e| format!("{e}"))?;
        w.write_all(&periods_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&roles_idx_buf).map_err(|e| format!("{e}"))?;
        std::io::copy(&mut BufReader::with_capacity(1 << 20, File::open(&snaps_tmp_p).map_err(|e| format!("{e}"))?), &mut w).map_err(|e| format!("{e}"))?;
        if consts_len > 0 {
            std::io::copy(&mut BufReader::with_capacity(1 << 20, File::open(&consts_tmp_p).map_err(|e| format!("{e}"))?), &mut w).map_err(|e| format!("{e}"))?;
        }
        if soils_len > 0 {
            std::io::copy(&mut BufReader::with_capacity(1 << 20, File::open(&soils_tmp_p).map_err(|e| format!("{e}"))?), &mut w).map_err(|e| format!("{e}"))?;
        }
        w.write_all(&arena.buf).map_err(|e| format!("{e}"))?;
        w.flush().map_err(|e| format!("{e}"))?;
    }
    let _ = fs::remove_dir_all(&tmp_dir);

    if output_bin.exists() {
        let _ = fs::remove_file(output_bin);
    }
    fs::rename(&tmp, output_bin).map_err(|e| format!("{e}"))?;
    let sz = fs::metadata(output_bin).map(|m| m.len()).unwrap_or(0);
    if let Ok(j) = serde_json::to_string_pretty(&CatastroManifest { sig: build_sig, size: sz }) {
        let _ = fs::write(&manifest_p, j);
    }
    let _ = tx.send(EtlProgress::Log(format!(
        "catastro.bin listo: {} periodos, {} roles cruzados ({:.2} MB).",
        sorted_periods.len(),
        num_roles,
        sz as f64 / (1024.0 * 1024.0)
    )));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_line_with_utf8_degree_and_latin1_enie_parses_exact_fields() {
        // Caso real de BRTMPNACROL_NAC_2025_1.gz con 'º' en UTF-8 (\xc2\xba) -> 40 caracteres exactos en dir
        let mut utf8_line = Vec::new();
        utf8_line.extend_from_slice(b"1420120251       "); // 17 chars
        utf8_line.extend_from_slice(b"PUDAHUEL/JUEGOS INF S/N\xc2\xba                "); // 40 chars (41 bytes)
        utf8_line.extend_from_slice(b"01496"); // 57..62 manzana
        utf8_line.extend_from_slice(b"00130"); // 62..67 predio
        utf8_line.extend_from_slice(b"N");     // 67 serie
        utf8_line.extend_from_slice(b"0000000123456"); // 68..81 cuota_trim
        utf8_line.extend_from_slice(b"000000050000000"); // 81..96 avaluo_total
        utf8_line.extend_from_slice(b"000000000000000"); // 96..111 avaluo_exento
        utf8_line.extend_from_slice(b"0000");  // 111..115 anio_ex
        utf8_line.extend_from_slice(b"UH");    // 115..117 ubic + dest

        let mut allowed_c = HashSet::new();
        allowed_c.insert(14201);
        let allowed_r = HashSet::new();
        let mut pf = HashMap::new();
        let mut data = HashMap::new();
        let kept = scan_reader_line(&utf8_line, "RC", None, &allowed_c, &allowed_r, &mut pf, &mut data);
        assert_eq!(kept, 1);
        let rec = &data[&(2025, 1)][&(14201, 1496, 130)];
        assert_eq!(rec.serie, b'N');
        assert_eq!(rec.avaluo_total, 50_000_000);
        assert!(rec.direccion.contains("PUDAHUEL"));
        assert_eq!(rec.ubicacion, b'U');
        assert_eq!(rec.destino, b'H');

        // Caso Latin-1 con 'Ñ' (0xD1) — 1 byte por carácter
        let mut lat1 = Vec::new();
        lat1.extend_from_slice(b"0730120262A      "); // 17 bytes
        lat1.extend_from_slice(b"CA\xd1A BRAVA 123                          "); // 40 bytes
        lat1.extend_from_slice(b"00500"); // manzana
        lat1.extend_from_slice(b"00012"); // predio
        lat1.extend_from_slice(b"A");     // serie
        lat1.extend_from_slice(b"0000000010000"); // cuota_trim
        lat1.extend_from_slice(b"000000080000000"); // avaluo_total
        lat1.extend_from_slice(b"000000000000000"); // avaluo_exento
        lat1.extend_from_slice(b"2055");  // anio_ex
        lat1.extend_from_slice(b"RA");    // ubic + dest

        allowed_c.insert(7301);
        let kept2 = scan_reader_line(&lat1, "RC", None, &allowed_c, &allowed_r, &mut pf, &mut data);
        assert_eq!(kept2, 1);
        let rec2 = &data[&(2026, 2)][&(7301, 500, 12)];
        assert_eq!(rec2.serie, b'A');
        assert_eq!(rec2.avaluo_total, 80_000_000);
        assert_eq!(rec2.anio_termino_exencion, 2055);
        assert!((rec2.flags & SNAP_FLAG_EXENCION_INDEF) != 0);
        assert!((rec2.flags & SNAP_FLAG_ASEO) != 0);
    }

    #[test]
    fn comuna_pack_seek_and_shard_build_skips_unchanged() {
        let tmp = std::env::temp_dir().join("visor_cat_pack_v2_test");
        let _ = fs::remove_dir_all(&tmp);
        let raw_dir = tmp.join("catastros");
        let cdir = tmp.join("comunas");
        let packs_dir = tmp.join("packs");
        fs::create_dir_all(&raw_dir).unwrap();

        // Crear un archivo RC sintético con 2 comunas distintas (Linares 7301 y Chillán 16101)
        let mk_rc_line = |com: &str, dir: &str, mz: &str, pr: &str, av: &str| {
            format!("{com}20262A      {dir:<40}{mz}{pr}A0000000010000{av}0000000000000000000RA\n")
        };
        let content = format!(
            "{}{}",
            mk_rc_line("07301", "CAMINO LINARES", "00500", "00012", "000000080000000"),
            mk_rc_line("16101", "AV CHILLAN", "00100", "00005", "000000045000000"),
        );
        fs::write(raw_dir.join("BRTMPNACROL_2026_2.txt"), content.as_bytes()).unwrap();

        let mk_shard = |key: &str, name: &str, code: u32, mz: u32, pr: u32| {
            let cp = crate::etl_sii::ComunaParsed {
                comuna_name: name.to_owned(),
                comuna_code: code,
                srs_id: 32719,
                origin_mx: 0.0,
                origin_my: 0.0,
                props: vec![crate::etl_sii::RawProp {
                    min_x: 0.0, min_y: 0.0, max_x: 10.0, max_y: 10.0,
                    area_m2: 100.0, comuna_idx: 0, destino: b'A' as u16,
                    manzana: mz, predio: pr, poly_start: 0, poly_count: 1,
                    d_off: 0, d_len: 0, bc_off: 0, bc_len: 0, avaluo: 1, semestre: 2, agno: 2026,
                }],
                polys: vec![(0, 1)],
                rings: vec![(0, 3)],
                verts_rel: vec![[0.0, 0.0], [10.0, 0.0], [0.0, 10.0]],
                arena: Vec::new(),
            };
            crate::etl_sii::save_rc2(&cdir.join(key).join("roles.rc2"), 1, 1, &cp).unwrap();
            crate::data::ActiveComunaEntry { key: key.into(), code, name: name.into(), num_props: 1 }
        };

        let a1 = vec![mk_shard("VII_LINARES", "Linares", 7301, 500, 12)];
        let cancel = AtomicBool::new(false);
        let (tx, _rx) = std::sync::mpsc::channel();
        // 1. Primera corrida: crea pack v2 + Linares cbin/fidx
        assert!(build_catastro_comuna_shards(&raw_dir, &cdir, &a1, &packs_dir, false, &cancel, &tx).unwrap());
        let lin_cbin = cdir.join("VII_LINARES").join("catastro.cbin");
        let lin_mt1 = fs::metadata(&lin_cbin).unwrap().modified().unwrap();
        // 2. Segunda corrida igual: 0 trabajo
        assert!(!build_catastro_comuna_shards(&raw_dir, &cdir, &a1, &packs_dir, false, &cancel, &tx).unwrap());
        // 3. Sumar Chillán: Linares NO se toca, solo se genera Chillán
        let a2 = vec![a1[0].clone(), mk_shard("XVI_CHILLAN", "Chillán", 16101, 100, 5)];
        assert!(build_catastro_comuna_shards(&raw_dir, &cdir, &a2, &packs_dir, false, &cancel, &tx).unwrap());
        let lin_mt2 = fs::metadata(&lin_cbin).unwrap().modified().unwrap();
        assert_eq!(lin_mt1, lin_mt2, "Linares no debía reescribirse al agregar Chillán");
        let mut store = crate::catastro::CatastroStore::open_sharded(&cdir, &a2);
        assert_eq!(store.lookup(7301, 500, 12).unwrap().snapshots[0].avaluo_total, 80_000_000);
        assert_eq!(store.lookup(16101, 100, 5).unwrap().snapshots[0].avaluo_total, 45_000_000);
        let _ = fs::remove_dir_all(&tmp);
    }
}

