//! High-performance native Rust downloader & streaming bulk ingester for SII public company datasets (2005–2024+).
//!
//! Speed architecture (zero extra crates, zero `tokio`):
//! - Instant 24-byte cache freshness check (`< 0.1 ms`) when already downloaded & indexed.
//! - Parallel ZIP downloads (`std::thread::scope`, atomic `.part` -> final rename).
//! - Direct ZIP streaming (`BufReader<ZipFile>`): NEVER extracts 3.5 GB of raw TXT/CSV files to disk.
//! - Reverse-chronological ingest (`2024 -> 2005`) with a 15 MB flat `RutBitset`: inserts each
//!   company ONCE with plain `INSERT OR IGNORE` (~1.7M writes instead of ~25M `ON CONFLICT DO UPDATE`s).
//! - Sequential heap append on `company_history` (no `WITHOUT ROWID` thrashing, no index during load),
//!   followed by a single external-merge-sort `CREATE UNIQUE INDEX` at the end.
//! - Zero heap allocations per line (reused byte/string/column buffers + inline numeric parsers).
//! - Atomic DB build (`portal_chile.db.tmp` -> `portal_chile.db`) so cancellation never corrupts an existing DB.
//! - Per-entry `ingest_manifest` table so adding a new annual file only ingests that single year (~5–10 s).

use crate::portal_empresas::graph_index::{db_signature, GraphIndex};
use crate::portal_empresas::models::compute_dv;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use zip::ZipArchive;

#[allow(dead_code)]
pub const SII_DATA_DIR: &str = "data/empresas_sii";
pub const COMPOSICION_ZIP: &str = "composicion_sociedades.zip";
pub const COMPOSICION_URL: &str = "https://www.sii.cl/sobre_el_sii/composicion_sociedades.zip";

pub const EMPRESAS_URLS: &[(&str, &str)] = &[
    ("PUB_EMPRESAS_PJ_2020_A_2024.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2020_A_2024.zip"),
    ("PUB_EMPRESAS_PJ_2015_A_2019.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2015_A_2019.zip"),
    ("PUB_EMPRESAS_PJ_2010_A_2014.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2010_A_2014.zip"),
    ("PUB_EMPRESAS_PJ_2005_A_2009.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2005_A_2009.zip"),
];

const MAX_BITSET_RUT: u32 = 120_000_000;

#[derive(Debug, Clone)]
pub enum IngestMessage {
    Progress { step: String, fraction: f32 },
    Finished { message: String },
    Error { error: String },
}

fn send(tx: &Option<Sender<IngestMessage>>, step: impl Into<String>, fraction: f32) {
    let msg = step.into();
    if let Some(t) = tx {
        let _ = t.send(IngestMessage::Progress { step: msg, fraction });
    }
}

/// Bitset plano de 15 MB para RUTs chilenos (`0..120_000_000`) con `O(1)` 1-ciclo CPU.
struct RutBitset {
    bits: Vec<u64>,
    overflow: HashSet<u32>,
}

impl RutBitset {
    fn new() -> Self {
        let words = ((MAX_BITSET_RUT as usize) + 63) / 64;
        Self {
            bits: vec![0u64; words],
            overflow: HashSet::new(),
        }
    }

    /// Devuelve `true` si es la **primera vez** que se ve `rut` (y lo marca como visto).
    #[inline]
    fn insert(&mut self, rut: u32) -> bool {
        if rut < MAX_BITSET_RUT {
            let idx = (rut >> 6) as usize;
            let mask = 1u64 << (rut & 63);
            let w = &mut self.bits[idx];
            if (*w & mask) != 0 {
                false
            } else {
                *w |= mask;
                true
            }
        } else {
            self.overflow.insert(rut)
        }
    }
}

/// Buffers reutilizados entre millones de líneas (0 allocaciones por fila).
struct LineScratch {
    raw: Vec<u8>,
    text: String,
    cols: Vec<(usize, usize)>,
    rut_buf: String,
    dv_buf: String,
    trab_buf: String,
    pct_buf: String,
    rut_soc_buf: String,
    rut_socio_buf: String,
}

impl LineScratch {
    fn new() -> Self {
        Self {
            raw: Vec::with_capacity(1024),
            text: String::with_capacity(1024),
            cols: Vec::with_capacity(32),
            rut_buf: String::with_capacity(16),
            dv_buf: String::with_capacity(4),
            trab_buf: String::with_capacity(16),
            pct_buf: String::with_capacity(16),
            rut_soc_buf: String::with_capacity(16),
            rut_socio_buf: String::with_capacity(16),
        }
    }
}

#[derive(Clone)]
enum DataSource {
    ZipEntry {
        zip_path: PathBuf,
        entry_name: String,
        display_name: String,
        sig_size: u64,
        sig_mtime: u64,
    },
    RawFile {
        path: PathBuf,
        display_name: String,
        sig_size: u64,
        sig_mtime: u64,
    },
}

impl DataSource {
    fn manifest_key(&self) -> String {
        match self {
            DataSource::ZipEntry {
                zip_path,
                entry_name,
                ..
            } => {
                let z = zip_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("zip");
                format!("zip:{z}!{entry_name}")
            }
            DataSource::RawFile { display_name, .. } => format!("file:{display_name}"),
        }
    }

    fn display_name(&self) -> &str {
        match self {
            DataSource::ZipEntry { display_name, .. } => display_name,
            DataSource::RawFile { display_name, .. } => display_name,
        }
    }

    fn sig(&self) -> (u64, u64) {
        match self {
            DataSource::ZipEntry {
                sig_size,
                sig_mtime,
                ..
            }
            | DataSource::RawFile {
                sig_size,
                sig_mtime,
                ..
            } => (*sig_size, *sig_mtime),
        }
    }

    /// Extrae el año más alto mencionado en el nombre (ej. `PUB_EMPRESAS_PJ_2024.txt` -> `2024`).
    fn sort_year_desc_key(&self) -> (u32, String) {
        let name = self.display_name().to_ascii_uppercase();
        let mut best_year = 0u32;
        let bytes = name.as_bytes();
        if bytes.len() >= 4 {
            for i in 0..=(bytes.len() - 4) {
                if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
                    if let Ok(s) = std::str::from_utf8(&bytes[i..i + 4]) {
                        if let Ok(y) = s.parse::<u32>() {
                            if (1990..=2100).contains(&y) && y > best_year {
                                best_year = y;
                            }
                        }
                    }
                }
            }
        }
        (best_year, name)
    }
}

pub fn download_and_ingest(
    db_path: &Path,
    cache_path: &Path,
    sii_dir: &Path,
    force_redownload: bool,
    tx: Option<Sender<IngestMessage>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    // Atajo 1 (< 0.1 ms): si SQLite y caché binaria ya existen y coinciden, NO descargar ni reprocesar nada.
    if !force_redownload && GraphIndex::is_binary_cache_fresh(cache_path, db_path) {
        let msg = "Empresas SII ya está descargado y procesado (sin cambios). Marca 'Forzar re-descarga' solo si deseas reemplazarlo.";
        send(&tx, msg, 1.0);
        if let Some(t) = tx {
            let _ = t.send(IngestMessage::Finished {
                message: msg.into(),
            });
        }
        return Ok(());
    }

    // Atajo 2: si portal_chile.db ya está listo (> 50 MB) y solo falta/cambió el índice .bin, reconstruir SOLO el .bin.
    let db_len = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if !force_redownload
        && db_len > 50 * 1024 * 1024
        && !GraphIndex::is_binary_cache_fresh(cache_path, db_path)
    {
        check_cancel(&cancel)?;
        send(
            &tx,
            "SQLite ya existe; reconstruyendo solo índice binario SoA + grafo CSR...",
            0.50,
        );
        let idx = GraphIndex::build_from_sqlite(db_path, |msg, f| {
            send(&tx, msg, 0.50 + f * 0.48);
        })?;
        let (sz, mt) = db_signature(db_path)?;
        idx.save_binary(cache_path, sz, mt)?;
        let summary = format!(
            "Listo (índice reconstruido sin re-descargar): {} nodos · {} aristas societarias",
            idx.node_count(),
            idx.edge_count()
        );
        send(&tx, &summary, 1.0);
        if let Some(t) = tx {
            let _ = t.send(IngestMessage::Finished { message: summary });
        }
        return Ok(());
    }

    fs::create_dir_all(sii_dir).map_err(|e| format!("Error creando {}: {}", sii_dir.display(), e))?;

    // Determinar qué ZIPs faltan (o todos si force_redownload) y descargar en PARALELO.
    let mut jobs: Vec<(String, String, PathBuf)> = Vec::new();
    let comp_zip = sii_dir.join(COMPOSICION_ZIP);
    if force_redownload || !is_valid_file(&comp_zip, 1024) {
        jobs.push((
            COMPOSICION_ZIP.to_string(),
            COMPOSICION_URL.to_string(),
            comp_zip,
        ));
    }
    for &(filename, url) in EMPRESAS_URLS {
        let zp = sii_dir.join(filename);
        if force_redownload || !is_valid_file(&zp, 1024) {
            jobs.push((filename.to_string(), url.to_string(), zp));
        }
    }

    if !jobs.is_empty() {
        check_cancel(&cancel)?;
        send(
            &tx,
            format!("Descargando {} archivo(s) SII en paralelo...", jobs.len()),
            0.05,
        );
        let errors: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .iter()
                .map(|(name, url, dest)| {
                    let cancel_ref = &cancel;
                    let tx_ref = &tx;
                    scope.spawn(move || -> Result<(), String> {
                        let agent = ureq::builder()
                            .timeout(std::time::Duration::from_secs(180))
                            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) VisorRolesRust/3.2")
                            .build();
                        send(tx_ref, format!("Descargando {name}..."), 0.10);
                        download_file_atomic(&agent, url, dest, cancel_ref)
                    })
                })
                .collect();
            let mut errs = Vec::new();
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => errs.push(e),
                    Err(_) => errs.push("Hilo de descarga interrumpido.".into()),
                }
            }
            errs
        });
        if let Some(first_err) = errors.into_iter().next() {
            return Err(first_err);
        }
    } else {
        send(&tx, "Todos los ZIPs SII ya están descargados (omitidos).", 0.14);
    }

    ingest_local_dir_internal(db_path, cache_path, sii_dir, force_redownload, tx, cancel)
}

pub fn ingest_local_dir(
    db_path: &Path,
    cache_path: &Path,
    sii_dir: &Path,
    tx: Option<Sender<IngestMessage>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    ingest_local_dir_internal(db_path, cache_path, sii_dir, true, tx, cancel)
}

fn ingest_local_dir_internal(
    db_path: &Path,
    cache_path: &Path,
    sii_dir: &Path,
    force_full_rebuild: bool,
    tx: Option<Sender<IngestMessage>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    // Recolectar fuentes PJ directamente desde ZIPs (streaming, 0 GB extraídos) o fallback TXT/CSV locales.
    let mut pj_sources = collect_pj_sources(sii_dir)?;
    if pj_sources.is_empty() {
        return Err(format!(
            "No se encontraron archivos ZIP ni TXT/CSV en {}. Descarga primero las bases del SII.",
            sii_dir.display()
        ));
    }
    // ORDEN CLAVE: años más NUEVOS primero (2024 -> 2005) para insertar `companies` una sola vez por RUT.
    pj_sources.sort_by(|a, b| b.sort_year_desc_key().cmp(&a.sort_year_desc_key()));

    let comp_source = find_composicion_source(sii_dir);

    let db_exists = db_path.exists() && fs::metadata(db_path).map(|m| m.len()).unwrap_or(0) > 1024;
    if !force_full_rebuild && db_exists {
        if let Ok(done) = try_incremental_ingest(
            db_path,
            cache_path,
            &pj_sources,
            comp_source.as_ref(),
            &tx,
            &cancel,
        ) {
            if done {
                return Ok(());
            }
        }
    }

    // Reconstrucción completa turbo sobre archivo temporal -> swap atómico al final (nunca corrompe una DB sana).
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Error creando {}: {}", parent.display(), e))?;
        }
    }
    let tmp_db = db_path.with_extension("db.building");
    let _ = fs::remove_file(&tmp_db);
    let _ = fs::remove_file(tmp_db.with_extension("db.building-wal"));
    let _ = fs::remove_file(tmp_db.with_extension("db.building-shm"));

    let mut conn = Connection::open(&tmp_db)
        .map_err(|e| format!("Error creando DB temporal {}: {}", tmp_db.display(), e))?;
    conn.execute_batch(
        "
        PRAGMA page_size = 16384;
        PRAGMA journal_mode = OFF;
        PRAGMA synchronous = OFF;
        PRAGMA locking_mode = EXCLUSIVE;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -512000;
        PRAGMA mmap_size = 1073741824;
        PRAGMA threads = 4;
        CREATE TABLE companies (
            rut_digits               TEXT PRIMARY KEY,
            dv                       TEXT NOT NULL DEFAULT '',
            razon_social             TEXT NOT NULL DEFAULT '',
            ultimo_anio              INTEGER NOT NULL DEFAULT 0,
            tramo_ventas             INTEGER NOT NULL DEFAULT 0,
            n_trabajadores           INTEGER NOT NULL DEFAULT 0,
            tramo_capital_positivo   INTEGER,
            tramo_capital_negativo   INTEGER,
            rubro                    TEXT NOT NULL DEFAULT '',
            subrubro                 TEXT NOT NULL DEFAULT '',
            actividad_economica      TEXT NOT NULL DEFAULT '',
            region                   TEXT NOT NULL DEFAULT '',
            provincia                TEXT NOT NULL DEFAULT '',
            comuna                   TEXT NOT NULL DEFAULT '',
            tipo_contribuyente       TEXT NOT NULL DEFAULT '',
            subtipo_contribuyente    TEXT NOT NULL DEFAULT '',
            fecha_inicio_actividades TEXT NOT NULL DEFAULT '',
            fecha_termino_giro       TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE company_history (
            rut_digits             TEXT NOT NULL,
            anio_comercial         INTEGER NOT NULL,
            tramo_ventas           INTEGER NOT NULL DEFAULT 0,
            n_trabajadores         INTEGER NOT NULL DEFAULT 0,
            tramo_capital_positivo INTEGER,
            tramo_capital_negativo INTEGER,
            rubro                  TEXT NOT NULL DEFAULT '',
            actividad_economica    TEXT NOT NULL DEFAULT '',
            region                 TEXT NOT NULL DEFAULT '',
            comuna                 TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE ownership (
            rut_sociedad TEXT NOT NULL,
            rut_socio    TEXT NOT NULL,
            porcentaje   REAL
        );
        CREATE TABLE ingest_manifest (
            entry_name TEXT PRIMARY KEY,
            zip_size   INTEGER NOT NULL,
            zip_mtime  INTEGER NOT NULL,
            rows       INTEGER NOT NULL
        );
        ",
    )
    .map_err(|e| format!("Error inicializando esquema turbo SQLite: {}", e))?;

    let mut seen_ruts = RutBitset::new();
    let mut scratch = LineScratch::new();
    let total_files = pj_sources.len();

    for (i, src) in pj_sources.iter().enumerate() {
        check_cancel(&cancel)?;
        let frac = 0.16 + (i as f32 / total_files.max(1) as f32) * 0.56;
        send(
            &tx,
            format!(
                "Streaming {} ({}/{}, más reciente→antiguo)...",
                src.display_name(),
                i + 1,
                total_files
            ),
            frac,
        );
        let rows = ingest_pj_source(&mut conn, src, Some(&mut seen_ruts), &mut scratch, &cancel)?;
        let (sz, mt) = src.sig();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
            params![src.manifest_key(), sz as i64, mt as i64, rows as i64],
        );
    }

    if let Some(ref csrc) = comp_source {
        check_cancel(&cancel)?;
        send(&tx, "Streaming composición de sociedades...", 0.74);
        let rows = ingest_composicion_source(&mut conn, csrc, &mut scratch, &cancel)?;
        let (sz, mt) = csrc.sig();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
            params![csrc.manifest_key(), sz as i64, mt as i64, rows as i64],
        );
    }

    check_cancel(&cancel)?;
    send(
        &tx,
        "Construyendo índice único de historial (external merge-sort)...",
        0.79,
    );
    conn.execute_batch(
        "
        PRAGMA threads = 4;
        CREATE UNIQUE INDEX IF NOT EXISTS idx_company_history_rut_anio
            ON company_history(rut_digits, anio_comercial);
        PRAGMA locking_mode = NORMAL;
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        ",
    )
    .map_err(|e| format!("Error creando índice de historial: {}", e))?;
    drop(conn);

    // Swap atómico sobre la DB definitiva
    let _ = fs::remove_file(db_path.with_extension("db-wal"));
    let _ = fs::remove_file(db_path.with_extension("db-shm"));
    if db_path.exists() {
        let bak = db_path.with_extension("db.old");
        let _ = fs::remove_file(&bak);
        let _ = fs::rename(db_path, &bak);
        if let Err(e) = fs::rename(&tmp_db, db_path) {
            let _ = fs::rename(&bak, db_path);
            return Err(format!("Error reemplazando {}: {}", db_path.display(), e));
        }
        let _ = fs::remove_file(&bak);
    } else {
        fs::rename(&tmp_db, db_path)
            .map_err(|e| format!("Error moviendo {} -> {}: {}", tmp_db.display(), db_path.display(), e))?;
    }

    rebuild_and_save_graph_cache(db_path, cache_path, &tx, &cancel)
}

/// Intenta ingesta incremental (solo años/archivos nuevos según `ingest_manifest`).
/// Devuelve `Ok(true)` si terminó todo (o no había cambios), `Ok(false)` si conviene rebuild completo.
fn try_incremental_ingest(
    db_path: &Path,
    cache_path: &Path,
    pj_sources: &[DataSource],
    comp_source: Option<&DataSource>,
    tx: &Option<Sender<IngestMessage>>,
    cancel: &AtomicBool,
) -> Result<bool, String> {
    let mut conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    let has_manifest: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='ingest_manifest'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_manifest {
        return Ok(false);
    }
    let mut manifest: HashMap<String, (u64, u64)> = HashMap::new();
    {
        let mut st = conn
            .prepare("SELECT entry_name, zip_size, zip_mtime FROM ingest_manifest")
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (k, sz, mt) in rows.flatten() {
            manifest.insert(k, (sz, mt));
        }
    }

    let pending_pj: Vec<&DataSource> = pj_sources
        .iter()
        .filter(|s| manifest.get(&s.manifest_key()) != Some(&s.sig()))
        .collect();
    let comp_pending = comp_source
        .filter(|c| manifest.get(&c.manifest_key()) != Some(&c.sig()));

    if pending_pj.is_empty() && comp_pending.is_none() {
        if !GraphIndex::is_binary_cache_fresh(cache_path, db_path) {
            drop(conn);
            rebuild_and_save_graph_cache(db_path, cache_path, tx, cancel)?;
            return Ok(true);
        }
        let msg = "Empresas SII al día (todos los años ya procesados).";
        send(tx, msg, 1.0);
        if let Some(t) = tx {
            let _ = t.send(IngestMessage::Finished {
                message: msg.into(),
            });
        }
        return Ok(true);
    }

    // Si cambian muchos archivos (> 3), el rebuild completo con heap append + merge-sort es mucho más rápido.
    if pending_pj.len() > 3 {
        return Ok(false);
    }

    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -256000;",
    )
    .map_err(|e| e.to_string())?;

    let mut scratch = LineScratch::new();
    for (i, src) in pending_pj.iter().enumerate() {
        check_cancel(cancel)?;
        send(
            tx,
            format!(
                "Actualización incremental {} ({}/{})...",
                src.display_name(),
                i + 1,
                pending_pj.len()
            ),
            0.25 + (i as f32 / pending_pj.len().max(1) as f32) * 0.40,
        );
        let rows = ingest_pj_source(&mut conn, src, None, &mut scratch, cancel)?;
        let (sz, mt) = src.sig();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
            params![src.manifest_key(), sz as i64, mt as i64, rows as i64],
        );
    }

    if let Some(csrc) = comp_pending {
        check_cancel(cancel)?;
        send(tx, "Actualizando composición de sociedades...", 0.72);
        conn.execute_batch("DELETE FROM ownership;")
            .map_err(|e| e.to_string())?;
        let rows = ingest_composicion_source(&mut conn, csrc, &mut scratch, cancel)?;
        let (sz, mt) = csrc.sig();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
            params![csrc.manifest_key(), sz as i64, mt as i64, rows as i64],
        );
    }

    drop(conn);
    rebuild_and_save_graph_cache(db_path, cache_path, tx, cancel)?;
    Ok(true)
}

fn rebuild_and_save_graph_cache(
    db_path: &Path,
    cache_path: &Path,
    tx: &Option<Sender<IngestMessage>>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    check_cancel(cancel)?;
    send(tx, "Construyendo índice binario SoA + grafo CSR...", 0.86);
    let idx = GraphIndex::build_from_sqlite(db_path, |msg, f| {
        send(tx, msg, 0.86 + f * 0.12);
    })?;
    let (sz, mt) = db_signature(db_path)?;
    idx.save_binary(cache_path, sz, mt)?;

    let summary = format!(
        "Listo: {} nodos · {} aristas societarias",
        idx.node_count(),
        idx.edge_count()
    );
    send(tx, &summary, 1.0);
    if let Some(t) = tx {
        let _ = t.send(IngestMessage::Finished { message: summary });
    }
    Ok(())
}

fn collect_pj_sources(sii_dir: &Path) -> Result<Vec<DataSource>, String> {
    let mut sources = Vec::new();
    // 1. Preferir streaming directo desde los ZIPs compactos (no requiere extraer 3.5 GB a disco)
    for &(filename, _) in EMPRESAS_URLS {
        let zp = sii_dir.join(filename);
        if !is_valid_file(&zp, 64) {
            continue;
        }
        let (sz, mt) = db_signature(&zp)?;
        let file = File::open(&zp).map_err(|e| format!("Error abriendo {}: {}", zp.display(), e))?;
        let mut archive =
            ZipArchive::new(file).map_err(|e| format!("ZIP inválido {}: {}", zp.display(), e))?;
        for i in 0..archive.len() {
            let Ok(entry) = archive.by_index(i) else {
                continue;
            };
            if entry.is_dir() {
                continue;
            }
            let raw_name = entry.name().to_string();
            let low = raw_name.to_ascii_lowercase();
            if low.ends_with(".txt") || low.ends_with(".csv") {
                let disp = Path::new(&raw_name)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&raw_name)
                    .to_string();
                sources.push(DataSource::ZipEntry {
                    zip_path: zp.clone(),
                    entry_name: raw_name,
                    display_name: disp,
                    sig_size: sz,
                    sig_mtime: mt,
                });
            }
        }
    }
    if !sources.is_empty() {
        return Ok(sources);
    }

    // 2. Fallback: archivos TXT/CSV colocados manualmente en `empresas_pj_temp/`
    let temp_dir = sii_dir.join("empresas_pj_temp");
    let mut files = Vec::new();
    collect_files(&temp_dir, &mut files);
    for path in files {
        let (sz, mt) = db_signature(&path)?;
        let disp = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archivo")
            .to_string();
        sources.push(DataSource::RawFile {
            path,
            display_name: disp,
            sig_size: sz,
            sig_mtime: mt,
        });
    }
    Ok(sources)
}

fn find_composicion_source(sii_dir: &Path) -> Option<DataSource> {
    let zp = sii_dir.join(COMPOSICION_ZIP);
    if is_valid_file(&zp, 64) {
        if let Ok((sz, mt)) = db_signature(&zp) {
            if let Ok(file) = File::open(&zp) {
                if let Ok(mut archive) = ZipArchive::new(file) {
                    for i in 0..archive.len() {
                        if let Ok(entry) = archive.by_index(i) {
                            if entry.is_dir() {
                                continue;
                            }
                            let name = entry.name().to_string();
                            let low = name.to_ascii_lowercase();
                            if low.ends_with(".csv") || low.ends_with(".txt") {
                                let disp = Path::new(&name)
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(&name)
                                    .to_string();
                                return Some(DataSource::ZipEntry {
                                    zip_path: zp,
                                    entry_name: name,
                                    display_name: disp,
                                    sig_size: sz,
                                    sig_mtime: mt,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    let csv = sii_dir.join("composicion_sociedades.csv");
    if csv.exists() {
        if let Ok((sz, mt)) = db_signature(&csv) {
            return Some(DataSource::RawFile {
                path: csv,
                display_name: "composicion_sociedades.csv".into(),
                sig_size: sz,
                sig_mtime: mt,
            });
        }
    }
    None
}

#[inline]
fn is_valid_file(path: &Path, min_bytes: u64) -> bool {
    fs::metadata(path).map(|m| m.is_file() && m.len() >= min_bytes).unwrap_or(false)
}

#[inline]
fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Operación cancelada por el usuario.".into())
    } else {
        Ok(())
    }
}

fn download_file_atomic(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let part = dest.with_extension("zip.part");
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("Error descargando {}: {}", url, e))?;
    let mut reader = resp.into_reader();
    let f = File::create(&part).map_err(|e| format!("Error creando {}: {}", part.display(), e))?;
    let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, f);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if let Err(e) = check_cancel(cancel) {
            drop(writer);
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        let n = reader.read(&mut buf).map_err(|e| format!("Error leyendo red: {}", e))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("Error escribiendo disco: {}", e))?;
    }
    writer.flush().map_err(|e| format!("Error flush disco: {}", e))?;
    drop(writer);
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|e| format!("Error finalizando {}: {}", dest.display(), e))
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let low = ext.to_ascii_lowercase();
            if low == "txt" || low == "csv" {
                out.push(path);
            }
        }
    }
}

/// Decodifica UTF-8 o fallback Windows-1252 escribiendo directo en `out` (0 heap allocs tras warm-up).
#[inline]
fn decode_into_buf(bytes: &[u8], out: &mut String) {
    out.clear();
    if let Ok(s) = std::str::from_utf8(bytes) {
        out.push_str(s);
        return;
    }
    out.reserve(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x80 => '€',
            0x82 => '‚',
            0x84 => '„',
            0x85 => '…',
            0x91 => '‘',
            0x92 => '’',
            0x93 => '“',
            0x94 => '”',
            0x95 => '•',
            0x96 => '–',
            0x97 => '—',
            _ => b as char,
        };
        out.push(ch);
    }
}

#[inline]
fn split_ranges(line: &str, sep: u8, out: &mut Vec<(usize, usize)>) {
    out.clear();
    let bytes = line.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == sep {
            out.push((start, i));
            start = i + 1;
        }
    }
    out.push((start, bytes.len()));
}

#[inline]
fn col_trimmed<'a>(line: &'a str, cols: &[(usize, usize)], idx: usize) -> &'a str {
    let Some(&(s, e)) = cols.get(idx) else {
        return "";
    };
    line[s..e].trim().trim_matches('"')
}

#[inline]
fn extract_rut_digits_into(raw: &str, out: &mut String) -> Option<u32> {
    out.clear();
    let mut val = 0u64;
    for b in raw.bytes() {
        if b.is_ascii_digit() {
            out.push(b as char);
            val = val.saturating_mul(10).saturating_add((b - b'0') as u64);
        }
    }
    if out.is_empty() || val == 0 || val > u32::MAX as u64 {
        None
    } else {
        Some(val as u32)
    }
}

#[inline]
fn parse_i64_skip_dots(raw: &str, buf: &mut String) -> i64 {
    let t = raw.trim();
    if t.is_empty() {
        return 0;
    }
    if !t.contains('.') {
        return t.parse::<i64>().unwrap_or(0);
    }
    buf.clear();
    for b in t.bytes() {
        if b != b'.' {
            buf.push(b as char);
        }
    }
    buf.parse::<i64>().unwrap_or(0)
}

#[inline]
fn parse_opt_f64_comma(raw: &str, buf: &mut String) -> Option<f64> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if !t.contains(',') {
        return t.parse::<f64>().ok();
    }
    buf.clear();
    for ch in t.chars() {
        buf.push(if ch == ',' { '.' } else { ch });
    }
    buf.parse::<f64>().ok()
}

fn map_header(headers: &[String]) -> HashMap<&'static str, usize> {
    let mut map = HashMap::new();
    for (i, h) in headers.iter().enumerate() {
        let low = h.to_lowercase();
        if low.contains("comercial") {
            map.entry("anio").or_insert(i);
        } else if low.trim() == "rut" || (low.starts_with("rut ") && !low.contains("socio")) {
            map.entry("rut").or_insert(i);
        } else if low.trim() == "dv" {
            map.entry("dv").or_insert(i);
        } else if low.contains("social") {
            map.entry("razon").or_insert(i);
        } else if low.contains("ventas") {
            map.entry("ventas").or_insert(i);
        } else if low.contains("trabajadores") {
            map.entry("trabajadores").or_insert(i);
        } else if low.contains("inicio") {
            map.entry("inicio").or_insert(i);
        } else if low.contains("fecha") && low.contains("giro") {
            map.entry("termino").or_insert(i);
        } else if low.contains("tipo") && low.contains("contribuyente") {
            map.entry("tipo").or_insert(i);
        } else if low.contains("subtipo") {
            map.entry("subtipo").or_insert(i);
        } else if low.contains("positivo") {
            map.entry("cap_pos").or_insert(i);
        } else if low.contains("negativo") {
            map.entry("cap_neg").or_insert(i);
        } else if low.contains("subrubro") {
            map.entry("subrubro").or_insert(i);
        } else if low.contains("rubro") {
            map.entry("rubro").or_insert(i);
        } else if low.contains("actividad") {
            map.entry("actividad").or_insert(i);
        } else if low.contains("regi") {
            map.entry("region").or_insert(i);
        } else if low.contains("provincia") {
            map.entry("provincia").or_insert(i);
        } else if low.contains("comuna") {
            map.entry("comuna").or_insert(i);
        }
    }
    map
}

fn ingest_pj_source(
    conn: &mut Connection,
    source: &DataSource,
    seen_ruts: Option<&mut RutBitset>,
    scratch: &mut LineScratch,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    match source {
        DataSource::ZipEntry {
            zip_path,
            entry_name,
            ..
        } => {
            let file = File::open(zip_path)
                .map_err(|e| format!("Error abriendo {}: {}", zip_path.display(), e))?;
            let mut archive = ZipArchive::new(file)
                .map_err(|e| format!("ZIP inválido {}: {}", zip_path.display(), e))?;
            let entry = archive
                .by_name(entry_name)
                .map_err(|e| format!("Error entrada {entry_name}: {e}"))?;
            let mut reader = BufReader::with_capacity(512 * 1024, entry);
            ingest_pj_reader(conn, &mut reader, seen_ruts, scratch, cancel)
        }
        DataSource::RawFile { path, .. } => {
            let file = File::open(path)
                .map_err(|e| format!("Error abriendo {}: {}", path.display(), e))?;
            let mut reader = BufReader::with_capacity(512 * 1024, file);
            ingest_pj_reader(conn, &mut reader, seen_ruts, scratch, cancel)
        }
    }
}

fn ingest_pj_reader<R: BufRead>(
    conn: &mut Connection,
    reader: &mut R,
    mut seen_ruts: Option<&mut RutBitset>,
    scratch: &mut LineScratch,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    scratch.raw.clear();
    if reader.read_until(b'\n', &mut scratch.raw).map_err(|e| e.to_string())? == 0 {
        return Ok(0);
    }
    decode_into_buf(&scratch.raw, &mut scratch.text);
    let sep = if scratch.text.contains('\t') { b'\t' } else { b';' };
    let sep_ch = sep as char;
    let headers: Vec<String> = scratch
        .text
        .trim_end_matches(&['\r', '\n'][..])
        .split(sep_ch)
        .map(|s| s.trim().trim_matches('"').to_string())
        .collect();
    let idx = map_header(&headers);
    let Some(&rut_i) = idx.get("rut") else {
        return Ok(0);
    };
    let i_anio = idx.get("anio").copied();
    let i_dv = idx.get("dv").copied();
    let i_razon = idx.get("razon").copied();
    let i_ventas = idx.get("ventas").copied();
    let i_trab = idx.get("trabajadores").copied();
    let i_cap_pos = idx.get("cap_pos").copied();
    let i_cap_neg = idx.get("cap_neg").copied();
    let i_rubro = idx.get("rubro").copied();
    let i_subrubro = idx.get("subrubro").copied();
    let i_act = idx.get("actividad").copied();
    let i_region = idx.get("region").copied();
    let i_prov = idx.get("provincia").copied();
    let i_comuna = idx.get("comuna").copied();
    let i_tipo = idx.get("tipo").copied();
    let i_subtipo = idx.get("subtipo").copied();
    let i_inicio = idx.get("inicio").copied();
    let i_termino = idx.get("termino").copied();

    let fast_mode = seen_ruts.is_some();
    let hist_sql = if fast_mode {
        "INSERT INTO company_history (
            rut_digits, anio_comercial, tramo_ventas, n_trabajadores,
            tramo_capital_positivo, tramo_capital_negativo,
            rubro, actividad_economica, region, comuna
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
    } else {
        "INSERT OR REPLACE INTO company_history (
            rut_digits, anio_comercial, tramo_ventas, n_trabajadores,
            tramo_capital_positivo, tramo_capital_negativo,
            rubro, actividad_economica, region, comuna
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
    };
    let comp_sql = if fast_mode {
        // Carga inicial 2024 -> 2005: la primera aparición SIEMPRE es el año más reciente.
        "INSERT OR IGNORE INTO companies (
            rut_digits, dv, razon_social, ultimo_anio, tramo_ventas, n_trabajadores,
            tramo_capital_positivo, tramo_capital_negativo, rubro, subrubro,
            actividad_economica, region, provincia, comuna, tipo_contribuyente,
            subtipo_contribuyente, fecha_inicio_actividades, fecha_termino_giro
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)"
    } else {
        // Actualización incremental de 1 solo año nuevo
        "INSERT INTO companies (
            rut_digits, dv, razon_social, ultimo_anio, tramo_ventas, n_trabajadores,
            tramo_capital_positivo, tramo_capital_negativo, rubro, subrubro,
            actividad_economica, region, provincia, comuna, tipo_contribuyente,
            subtipo_contribuyente, fecha_inicio_actividades, fecha_termino_giro
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
        ON CONFLICT(rut_digits) DO UPDATE SET
            dv = excluded.dv,
            razon_social = excluded.razon_social,
            ultimo_anio = excluded.ultimo_anio,
            tramo_ventas = excluded.tramo_ventas,
            n_trabajadores = excluded.n_trabajadores,
            tramo_capital_positivo = excluded.tramo_capital_positivo,
            tramo_capital_negativo = excluded.tramo_capital_negativo,
            rubro = excluded.rubro,
            subrubro = excluded.subrubro,
            actividad_economica = excluded.actividad_economica,
            region = excluded.region,
            provincia = excluded.provincia,
            comuna = excluded.comuna,
            tipo_contribuyente = excluded.tipo_contribuyente,
            subtipo_contribuyente = excluded.subtipo_contribuyente,
            fecha_inicio_actividades = excluded.fecha_inicio_actividades,
            fecha_termino_giro = excluded.fecha_termino_giro
        WHERE excluded.ultimo_anio >= companies.ultimo_anio"
    };

    let tx = conn.transaction().map_err(|e| format!("Error tx SQLite: {}", e))?;
    let mut count = 0usize;

    {
        let mut hist_stmt = tx.prepare_cached(hist_sql).map_err(|e| e.to_string())?;
        let mut comp_stmt = tx.prepare_cached(comp_sql).map_err(|e| e.to_string())?;

        loop {
            if (count & 32767) == 0 {
                check_cancel(cancel)?;
            }
            scratch.raw.clear();
            if reader.read_until(b'\n', &mut scratch.raw).map_err(|e| e.to_string())? == 0 {
                break;
            }
            decode_into_buf(&scratch.raw, &mut scratch.text);
            let line = scratch.text.trim_end_matches(&['\r', '\n'][..]);
            if line.is_empty() {
                continue;
            }
            split_ranges(line, sep, &mut scratch.cols);
            let rut_raw = col_trimmed(line, &scratch.cols, rut_i);
            let Some(rut_u32) = extract_rut_digits_into(rut_raw, &mut scratch.rut_buf) else {
                continue;
            };

            let anio: i32 = i_anio
                .and_then(|i| col_trimmed(line, &scratch.cols, i).parse().ok())
                .unwrap_or(0);
            let ventas: i32 = i_ventas
                .and_then(|i| col_trimmed(line, &scratch.cols, i).parse().ok())
                .unwrap_or(0);
            let trabajadores: i64 = i_trab
                .map(|i| parse_i64_skip_dots(col_trimmed(line, &scratch.cols, i), &mut scratch.trab_buf))
                .unwrap_or(0);
            let cap_pos: Option<i32> =
                i_cap_pos.and_then(|i| col_trimmed(line, &scratch.cols, i).parse().ok());
            let cap_neg: Option<i32> =
                i_cap_neg.and_then(|i| col_trimmed(line, &scratch.cols, i).parse().ok());
            let rubro = i_rubro.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or("");
            let act = i_act.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or("");
            let region = i_region.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or("");
            let comuna = i_comuna.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or("");

            hist_stmt
                .execute(params![
                    &scratch.rut_buf,
                    anio,
                    ventas,
                    trabajadores,
                    cap_pos,
                    cap_neg,
                    rubro,
                    act,
                    region,
                    comuna
                ])
                .map_err(|e| e.to_string())?;

            // Solo tocar `companies` si es la PRIMERA vez que vemos este RUT (o en modo incremental).
            let should_write_company = match seen_ruts.as_deref_mut() {
                Some(bitset) => bitset.insert(rut_u32),
                None => true,
            };
            if should_write_company {
                let dv_raw = i_dv.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or("");
                scratch.dv_buf.clear();
                if dv_raw.is_empty() {
                    scratch.dv_buf.push(compute_dv(rut_u32));
                } else {
                    for ch in dv_raw.chars() {
                        scratch.dv_buf.push(ch.to_ascii_uppercase());
                    }
                }
                comp_stmt
                    .execute(params![
                        &scratch.rut_buf,
                        &scratch.dv_buf,
                        i_razon.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                        anio,
                        ventas,
                        trabajadores,
                        cap_pos,
                        cap_neg,
                        rubro,
                        i_subrubro.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                        act,
                        region,
                        i_prov.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                        comuna,
                        i_tipo.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                        i_subtipo.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                        i_inicio.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                        i_termino.map(|i| col_trimmed(line, &scratch.cols, i)).unwrap_or(""),
                    ])
                    .map_err(|e| e.to_string())?;
            }

            count += 1;
        }
    }

    tx.commit().map_err(|e| format!("Error commit SQLite: {}", e))?;
    Ok(count)
}

fn ingest_composicion_source(
    conn: &mut Connection,
    source: &DataSource,
    scratch: &mut LineScratch,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    match source {
        DataSource::ZipEntry {
            zip_path,
            entry_name,
            ..
        } => {
            let file = File::open(zip_path)
                .map_err(|e| format!("Error abriendo {}: {}", zip_path.display(), e))?;
            let mut archive = ZipArchive::new(file)
                .map_err(|e| format!("ZIP inválido {}: {}", zip_path.display(), e))?;
            let entry = archive
                .by_name(entry_name)
                .map_err(|e| format!("Error entrada {entry_name}: {e}"))?;
            let mut reader = BufReader::with_capacity(512 * 1024, entry);
            ingest_composicion_reader(conn, &mut reader, scratch, cancel)
        }
        DataSource::RawFile { path, .. } => {
            let file = File::open(path)
                .map_err(|e| format!("Error abriendo {}: {}", path.display(), e))?;
            let mut reader = BufReader::with_capacity(512 * 1024, file);
            ingest_composicion_reader(conn, &mut reader, scratch, cancel)
        }
    }
}

fn ingest_composicion_reader<R: BufRead>(
    conn: &mut Connection,
    reader: &mut R,
    scratch: &mut LineScratch,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    scratch.raw.clear();
    if reader.read_until(b'\n', &mut scratch.raw).map_err(|e| e.to_string())? == 0 {
        return Ok(0);
    }
    decode_into_buf(&scratch.raw, &mut scratch.text);
    let headers: Vec<String> = scratch
        .text
        .trim_end_matches(&['\r', '\n'][..])
        .split(';')
        .map(|s| s.trim().trim_matches('"').to_lowercase())
        .collect();

    let find = |needle: &str| headers.iter().position(|h| h.contains(needle));
    let Some(soc_i) = find("rut sociedad") else {
        return Ok(0);
    };
    let Some(socio_i) = find("rut socio") else {
        return Ok(0);
    };
    let pct_i = find("participa");

    let tx = conn.transaction().map_err(|e| format!("Error tx ownership: {}", e))?;
    let mut count = 0usize;
    {
        let mut stmt = tx
            .prepare_cached("INSERT INTO ownership (rut_sociedad, rut_socio, porcentaje) VALUES (?1, ?2, ?3)")
            .map_err(|e| e.to_string())?;
        loop {
            if (count & 32767) == 0 {
                check_cancel(cancel)?;
            }
            scratch.raw.clear();
            if reader.read_until(b'\n', &mut scratch.raw).map_err(|e| e.to_string())? == 0 {
                break;
            }
            decode_into_buf(&scratch.raw, &mut scratch.text);
            let line = scratch.text.trim_end_matches(&['\r', '\n'][..]);
            if line.is_empty() {
                continue;
            }
            split_ranges(line, b';', &mut scratch.cols);
            if extract_rut_digits_into(col_trimmed(line, &scratch.cols, soc_i), &mut scratch.rut_soc_buf).is_none()
                || extract_rut_digits_into(col_trimmed(line, &scratch.cols, socio_i), &mut scratch.rut_socio_buf).is_none()
            {
                continue;
            }
            let pct = pct_i.and_then(|i| {
                parse_opt_f64_comma(col_trimmed(line, &scratch.cols, i), &mut scratch.pct_buf)
            });
            stmt.execute(params![&scratch.rut_soc_buf, &scratch.rut_socio_buf, pct])
                .map_err(|e| e.to_string())?;
            count += 1;
        }
    }
    tx.commit().map_err(|e| format!("Error commit ownership: {}", e))?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portal_empresas::db::DetailDatabase;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn rut_bitset_tracks_seen_and_overflow() {
        let mut bs = RutBitset::new();
        assert!(bs.insert(76_019_328));
        assert!(!bs.insert(76_019_328));
        assert!(bs.insert(1));
        assert!(bs.insert(MAX_BITSET_RUT + 7));
        assert!(!bs.insert(MAX_BITSET_RUT + 7));
    }

    #[test]
    fn zero_alloc_parsers_handle_sii_formats() {
        let mut buf = String::new();
        assert_eq!(extract_rut_digits_into("76.019.328-K", &mut buf), Some(76_019_328));
        assert_eq!(buf, "76019328");
        assert_eq!(parse_i64_skip_dots("1.234.567", &mut buf), 1_234_567);
        assert_eq!(parse_opt_f64_comma("33,5", &mut buf), Some(33.5));
        decode_into_buf(b"A\xf1o", &mut buf);
        assert_eq!(buf, "Año");
    }

    #[test]
    fn streaming_zip_ingest_keeps_newest_year_and_is_incremental() {
        let dir = std::env::temp_dir().join(format!("visor_roles_sii_turbo_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let pj_zip = dir.join("PUB_EMPRESAS_PJ_2020_A_2024.zip");
        {
            let f = File::create(&pj_zip).unwrap();
            let mut zw = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            zw.start_file("PUB_EMPRESAS_PJ_2023.txt", opts).unwrap();
            zw.write_all(
                "Año comercial\tRUT\tDV\tRazón social\tTramo según ventas\tNúmero de trabajadores\tRubro económico\tActividad económica\tRegión\tComuna\n\
                 2023\t76019328\t3\tAGRO VIEJA SPA\t4\t10\tAGRICULTURA\tFRUTALES\tMAULE\tLINARES\n"
                    .as_bytes(),
            )
            .unwrap();
            zw.start_file("PUB_EMPRESAS_PJ_2024.txt", opts).unwrap();
            zw.write_all(
                "Año comercial\tRUT\tDV\tRazón social\tTramo según ventas\tNúmero de trabajadores\tRubro económico\tActividad económica\tRegión\tComuna\n\
                 2024\t76019328\t3\tAGRO NUEVA SPA\t6\t25\tAGRICULTURA\tARANDANOS\tMAULE\tLINARES\n"
                    .as_bytes(),
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let comp_zip = dir.join(COMPOSICION_ZIP);
        {
            let f = File::create(&comp_zip).unwrap();
            let mut zw = ZipWriter::new(f);
            zw.start_file("composicion_sociedades.csv", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(
                "RUT sociedad;RUT socio;Porcentaje participacion\n76019328;4630172;50,5\n".as_bytes(),
            )
            .unwrap();
            zw.finish().unwrap();
        }

        let db_path = dir.join("portal_chile.db");
        let cache_path = dir.join("portal_chile_graph.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        ingest_local_dir_internal(&db_path, &cache_path, &dir, false, None, cancel.clone()).unwrap();

        let db = DetailDatabase::open_readonly(&db_path).unwrap();
        let det = db.get_company_detail("76019328").unwrap().expect("company exists");
        assert_eq!(det.razon_social, "AGRO NUEVA SPA");
        assert_eq!(det.ultimo_anio, 2024);
        assert_eq!(det.tramo_ventas, 6);
        assert_eq!(det.history.len(), 2);
        assert_eq!(det.history[0].anio_comercial, 2023);
        assert_eq!(det.history[1].anio_comercial, 2024);
        drop(db);

        assert!(GraphIndex::is_binary_cache_fresh(&cache_path, &db_path));

        // Second call with force_redownload=false must short-circuit cleanly
        download_and_ingest(&db_path, &cache_path, &dir, false, None, cancel).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
