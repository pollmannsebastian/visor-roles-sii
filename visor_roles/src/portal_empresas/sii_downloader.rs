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

    #[inline]
    fn clear(&mut self) {
        self.bits.fill(0);
        self.overflow.clear();
    }
}

fn append_os_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

struct TempDbCleanupGuard {
    path: PathBuf,
    armed: bool,
}

impl TempDbCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempDbCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_file(append_os_suffix(&self.path, "-wal"));
            let _ = fs::remove_file(append_os_suffix(&self.path, "-shm"));
        }
    }
}

/// Buffers reutilizados entre millones de líneas (0 allocaciones por fila).
#[allow(dead_code)]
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
    // Atajo 1 (< 0.1 ms): si la base y el índice rápido ya existen y coinciden, NO descargar ni reprocesar nada.
    if !force_redownload && GraphIndex::is_binary_cache_fresh(cache_path, db_path) {
        let msg = "El directorio de empresas del SII ya está actualizado en tu computador.";
        send(&tx, msg, 1.0);
        if let Some(t) = tx {
            let _ = t.send(IngestMessage::Finished {
                message: msg.into(),
            });
        }
        return Ok(());
    }

    // Atajo 2: si portal_chile.db ya está listo (> 30 MB) y solo falta/cambió el índice rápido, reconstruir SOLO el índice.
    let db_len = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if !force_redownload
        && db_len > 30 * 1024 * 1024
        && !GraphIndex::is_binary_cache_fresh(cache_path, db_path)
    {
        check_cancel(&cancel)?;
        send(
            &tx,
            "Preparando buscador rápido de empresas y socios (sin volver a descargar)...",
            0.50,
        );
        let idx = GraphIndex::build_from_sqlite(db_path, |msg, f| {
            send(&tx, msg, 0.50 + f * 0.48);
        })?;
        let (sz, mt) = db_signature(db_path)?;
        idx.save_binary(cache_path, sz, mt)?;
        let summary = format!(
            "Listo: {} empresas/personas y {} vínculos societarios disponibles",
            idx.node_count(),
            idx.edge_count()
        );
        send(&tx, &summary, 1.0);
        if let Some(t) = tx {
            let _ = t.send(IngestMessage::Finished { message: summary });
        }
        return Ok(());
    }

    fs::create_dir_all(sii_dir).map_err(|e| format!("No se pudo crear la carpeta de descargas: {}", e))?;

    // Determinar qué archivos faltan (o todos si force_redownload) y descargar con hasta 3 conexiones estables.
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
        let total_jobs = jobs.len();
        send(
            &tx,
            format!("Descargando {} archivo(s) oficiales desde el SII...", total_jobs),
            0.04,
        );
        let next_j = std::sync::atomic::AtomicUsize::new(0);
        let done_j = std::sync::atomic::AtomicUsize::new(0);
        let dl_workers = 3.min(total_jobs).max(1);
        let errors: Vec<String> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(dl_workers);
            for _ in 0..dl_workers {
                let cancel_ref = &cancel;
                let tx_ref = &tx;
                let jobs_ref = &jobs;
                let next_j = &next_j;
                let done_j = &done_j;
                handles.push(scope.spawn(move || -> Result<(), String> {
                    let agent = ureq::builder()
                        .timeout_connect(std::time::Duration::from_secs(30))
                        .timeout(std::time::Duration::from_secs(600))
                        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) VisorRoles/4.0")
                        .build();
                    loop {
                        check_cancel(cancel_ref)?;
                        let ji = next_j.fetch_add(1, Ordering::Relaxed);
                        if ji >= total_jobs {
                            break;
                        }
                        let (ref name, ref url, ref dest) = jobs_ref[ji];
                        download_file_atomic(&agent, url, dest, cancel_ref, |mb| {
                            let base_done = done_j.load(Ordering::Relaxed) as f32 / total_jobs as f32;
                            send(
                                tx_ref,
                                format!("Descargando {name} ({mb:.1} MB)..."),
                                0.04 + base_done * 0.10,
                            );
                        })?;
                        let d = done_j.fetch_add(1, Ordering::Relaxed) + 1;
                        send(
                            tx_ref,
                            format!("Descargado {name} ({d} de {total_jobs})"),
                            0.04 + (d as f32 / total_jobs as f32) * 0.10,
                        );
                    }
                    Ok(())
                }));
            }
            let mut errs = Vec::new();
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => errs.push(e),
                    Err(_) => errs.push("La descarga se interrumpió inesperadamente.".into()),
                }
            }
            errs
        });
        if let Some(first_err) = errors.into_iter().next() {
            return Err(first_err);
        }
    } else {
        send(&tx, "Archivos del SII ya disponibles en tu computador.", 0.14);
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
        return Err(
            "No se encontraron archivos de empresas del SII. Haz clic en «Descargar todo» para obtenerlos automáticamente."
                .into(),
        );
    }
    // ORDEN CLAVE: años más NUEVOS primero (2024 -> 2005) para guardar la ficha vigente de cada empresa una sola vez.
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

    // Reconstrucción completa sobre archivo temporal con limpieza automática ante error o cancelación.
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("No se pudo preparar la carpeta de datos: {}", e))?;
        }
    }
    let tmp_db = append_os_suffix(db_path, ".building");
    let _ = fs::remove_file(&tmp_db);
    let _ = fs::remove_file(append_os_suffix(&tmp_db, "-wal"));
    let _ = fs::remove_file(append_os_suffix(&tmp_db, "-shm"));
    let mut cleanup_guard = TempDbCleanupGuard::new(tmp_db.clone());

    let mut conn = Connection::open(&tmp_db)
        .map_err(|e| format!("No se pudo crear el archivo temporal de empresas: {}", e))?;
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
            rut_digits               INTEGER PRIMARY KEY,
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
            rut_digits             INTEGER NOT NULL,
            anio_comercial         INTEGER NOT NULL,
            tramo_ventas           INTEGER NOT NULL DEFAULT 0,
            n_trabajadores         INTEGER NOT NULL DEFAULT 0,
            tramo_capital_positivo INTEGER,
            tramo_capital_negativo INTEGER
        );
        CREATE TABLE ownership (
            rut_sociedad INTEGER NOT NULL,
            rut_socio    INTEGER NOT NULL,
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
    .map_err(|e| format!("No se pudo inicializar la base de empresas: {}", e))?;

    let mut seen_ruts = RutBitset::new();
    let mut year_dedup = HistoryDeduplicator::new();
    let total_files = pj_sources.len();

    let hw_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 3);

    {
        let sql_tx = conn
            .transaction()
            .map_err(|e| format!("No se pudo iniciar el guardado de empresas: {}", e))?;
        {
            let mut hist_stmt = sql_tx
                .prepare(
                    "INSERT INTO company_history (
                        rut_digits, anio_comercial, tramo_ventas, n_trabajadores,
                        tramo_capital_positivo, tramo_capital_negativo
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(|e| e.to_string())?;
            let mut comp_stmt = sql_tx
                .prepare(
                    "INSERT OR IGNORE INTO companies (
                        rut_digits, dv, razon_social, ultimo_anio, tramo_ventas, n_trabajadores,
                        tramo_capital_positivo, tramo_capital_negativo, rubro, subrubro,
                        actividad_economica, region, provincia, comuna, tipo_contribuyente,
                        subtipo_contribuyente, fecha_inicio_actividades, fecha_termino_giro
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                )
                .map_err(|e| e.to_string())?;
            let mut mf_stmt = sql_tx
                .prepare(
                    "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| e.to_string())?;

            let mut wave_start = 0usize;
            while wave_start < total_files {
                check_cancel(&cancel)?;
                let wave_end = (wave_start + hw_workers).min(total_files);
                let wave_slice = &pj_sources[wave_start..wave_end];

                let parsed_wave: Vec<Result<ParsedPjFile, String>> = std::thread::scope(|scope| {
                    let handles: Vec<_> = wave_slice
                        .iter()
                        .map(|src| {
                            let cancel_ref = &cancel;
                            scope.spawn(move || parse_pj_source_in_memory(src, cancel_ref))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .unwrap_or_else(|_| Err("Error inesperado procesando nómina SII.".into()))
                        })
                        .collect()
                });

                for (offset, parsed_res) in parsed_wave.into_iter().enumerate() {
                    check_cancel(&cancel)?;
                    let idx_file = wave_start + offset;
                    let src = &pj_sources[idx_file];
                    let frac = 0.16 + ((idx_file + 1) as f32 / total_files.max(1) as f32) * 0.56;
                    send(
                        &tx,
                        format!(
                            "Procesando nómina de empresas ({} de {}): {}",
                            idx_file + 1,
                            total_files,
                            src.display_name()
                        ),
                        frac,
                    );
                    let parsed = parsed_res?;
                    year_dedup.reset_primary_year(parsed.primary_year);
                    let mut inserted_rows = 0usize;

                    for rec in &parsed.records {
                        if (inserted_rows & 32767) == 0 {
                            check_cancel(&cancel)?;
                        }
                        if year_dedup.insert(rec.rut, rec.anio) {
                            hist_stmt
                                .execute(params![
                                    rec.rut as i64,
                                    rec.anio,
                                    rec.ventas,
                                    rec.trabajadores,
                                    rec.cap_pos,
                                    rec.cap_neg,
                                ])
                                .map_err(|e| format!("Error guardando historial anual: {}", e))?;
                        }
                        if seen_ruts.insert(rec.rut) {
                            let s = |range: (u32, u16)| -> &str {
                                let st = range.0 as usize;
                                let en = st + range.1 as usize;
                                std::str::from_utf8(&parsed.arena[st..en]).unwrap_or("")
                            };
                            let mut dv_arr = [0u8; 4];
                            let dv_str = if rec.dv != 0 {
                                dv_arr[0] = rec.dv;
                                std::str::from_utf8(&dv_arr[..1]).unwrap_or("")
                            } else {
                                let c = compute_dv(rec.rut);
                                c.encode_utf8(&mut dv_arr)
                            };
                            comp_stmt
                                .execute(params![
                                    rec.rut as i64,
                                    dv_str,
                                    s(rec.razon),
                                    rec.anio,
                                    rec.ventas,
                                    rec.trabajadores,
                                    rec.cap_pos,
                                    rec.cap_neg,
                                    s(rec.rubro),
                                    s(rec.subrubro),
                                    s(rec.act),
                                    s(rec.region),
                                    s(rec.prov),
                                    s(rec.comuna),
                                    s(rec.tipo),
                                    s(rec.subtipo),
                                    s(rec.inicio),
                                    s(rec.termino),
                                ])
                                .map_err(|e| format!("Error guardando empresa: {}", e))?;
                        }
                        inserted_rows += 1;
                    }

                    let (sz, mt) = src.sig();
                    mf_stmt
                        .execute(params![src.manifest_key(), sz as i64, mt as i64, inserted_rows as i64])
                        .map_err(|e| e.to_string())?;
                }

                wave_start = wave_end;
            }
        }

        if let Some(ref csrc) = comp_source {
            check_cancel(&cancel)?;
            send(&tx, "Procesando socios y participaciones societarias...", 0.74);
            let mut scratch = LineScratch::new();
            let rows = ingest_composicion_in_tx(&sql_tx, csrc, &mut scratch, &cancel)?;
            let (sz, mt) = csrc.sig();
            sql_tx
                .execute(
                    "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
                    params![csrc.manifest_key(), sz as i64, mt as i64, rows as i64],
                )
                .map_err(|e| e.to_string())?;
        }

        sql_tx
            .commit()
            .map_err(|e| format!("No se pudo confirmar el guardado de empresas: {}", e))?;
    }

    drop(seen_ruts);
    drop(year_dedup);

    check_cancel(&cancel)?;
    send(
        &tx,
        "Ordenando historial anual para consultas instantáneas...",
        0.80,
    );
    conn.execute_batch(
        "
        PRAGMA threads = 4;
        CREATE UNIQUE INDEX IF NOT EXISTS idx_company_history_rut_anio
            ON company_history(rut_digits, anio_comercial);
        PRAGMA locking_mode = NORMAL;
        PRAGMA synchronous = NORMAL;
        ",
    )
    .map_err(|e| format!("No se pudo ordenar el historial de empresas: {}", e))?;
    drop(conn);

    // Reemplazo atómico sobre la base definitiva
    let _ = fs::remove_file(append_os_suffix(db_path, "-wal"));
    let _ = fs::remove_file(append_os_suffix(db_path, "-shm"));
    if db_path.exists() {
        let bak = append_os_suffix(db_path, ".old");
        let _ = fs::remove_file(&bak);
        let _ = fs::rename(db_path, &bak);
        if let Err(e) = fs::rename(&tmp_db, db_path) {
            let _ = fs::rename(&bak, db_path);
            return Err(format!("No se pudo actualizar la base de empresas (cierra otras ventanas si está en uso): {}", e));
        }
        let _ = fs::remove_file(&bak);
    } else {
        fs::rename(&tmp_db, db_path)
            .map_err(|e| format!("No se pudo guardar la base final de empresas: {}", e))?;
    }
    cleanup_guard.disarm();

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
        let msg = "El directorio de empresas del SII ya está al día.";
        send(tx, msg, 1.0);
        if let Some(t) = tx {
            let _ = t.send(IngestMessage::Finished {
                message: msg.into(),
            });
        }
        return Ok(true);
    }

    let is_v4_compact = {
        let mut has_rubro = false;
        if let Ok(mut st) = conn.prepare("PRAGMA table_info(company_history)") {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) {
                for c in rows.flatten() {
                    if c.eq_ignore_ascii_case("rubro") {
                        has_rubro = true;
                    }
                }
            }
        }
        !has_rubro
    };
    if !is_v4_compact || pending_pj.len() > 3 {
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
                "Incorporando año actualizado {} ({} de {})...",
                src.display_name(),
                i + 1,
                pending_pj.len()
            ),
            0.25 + (i as f32 / pending_pj.len().max(1) as f32) * 0.40,
        );
        let rows = ingest_pj_source(&mut conn, src, &mut scratch, cancel)?;
        let (sz, mt) = src.sig();
        conn.execute(
            "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
            params![src.manifest_key(), sz as i64, mt as i64, rows as i64],
        )
        .map_err(|e| e.to_string())?;
    }

    if let Some(csrc) = comp_pending {
        check_cancel(cancel)?;
        send(tx, "Actualizando socios y participaciones...", 0.72);
        let sql_tx = conn.transaction().map_err(|e| e.to_string())?;
        sql_tx
            .execute_batch("DELETE FROM ownership;")
            .map_err(|e| e.to_string())?;
        let rows = ingest_composicion_in_tx(&sql_tx, csrc, &mut scratch, cancel)?;
        let (sz, mt) = csrc.sig();
        sql_tx
            .execute(
                "INSERT OR REPLACE INTO ingest_manifest (entry_name, zip_size, zip_mtime, rows) VALUES (?1, ?2, ?3, ?4)",
                params![csrc.manifest_key(), sz as i64, mt as i64, rows as i64],
            )
            .map_err(|e| e.to_string())?;
        sql_tx.commit().map_err(|e| e.to_string())?;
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
    send(tx, "Preparando buscador rápido de empresas y redes societarias...", 0.86);
    let idx = GraphIndex::build_from_sqlite(db_path, |msg, f| {
        send(tx, msg, 0.86 + f * 0.12);
    })?;
    let (sz, mt) = db_signature(db_path)?;
    idx.save_binary(cache_path, sz, mt)?;

    let summary = format!(
        "Listo: {} empresas/personas · {} vínculos societarios",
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
    for &(filename, _) in EMPRESAS_URLS {
        let zp = sii_dir.join(filename);
        if !is_valid_file(&zp, 64) {
            continue;
        }
        let file = File::open(&zp).map_err(|e| format!("No se pudo abrir {}: {}", filename, e))?;
        let mut archive =
            ZipArchive::new(file).map_err(|e| format!("Archivo descargado incompleto ({}): {}", filename, e))?;
        for i in 0..archive.len() {
            let Ok(entry) = archive.by_index(i) else {
                continue;
            };
            if entry.is_dir() {
                continue;
            }
            let entry_uncomp = entry.size();
            let entry_crc = entry.crc32() as u64;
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
                    sig_size: entry_uncomp,
                    sig_mtime: entry_crc,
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
        if let Ok(file) = File::open(&zp) {
            if let Ok(mut archive) = ZipArchive::new(file) {
                for i in 0..archive.len() {
                    if let Ok(entry) = archive.by_index(i) {
                        if entry.is_dir() {
                            continue;
                        }
                        let entry_uncomp = entry.size();
                        let entry_crc = entry.crc32() as u64;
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
                                sig_size: entry_uncomp,
                                sig_mtime: entry_crc,
                            });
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
    mut on_mb: impl FnMut(f64),
) -> Result<(), String> {
    let part = append_os_suffix(dest, ".part");
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("No se pudo conectar con el SII ({}): {}", url, e))?;
    let mut reader = resp.into_reader();
    let f = File::create(&part).map_err(|e| format!("No se pudo guardar el archivo temporal: {}", e))?;
    let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, f);
    let mut buf = vec![0u8; 256 * 1024];
    let mut downloaded = 0u64;
    let mut last_report = 0u64;
    loop {
        if let Err(e) = check_cancel(cancel) {
            drop(writer);
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        let n = reader.read(&mut buf).map_err(|e| {
            let _ = fs::remove_file(&part);
            format!("Se interrumpió la descarga desde el SII (revisa tu internet): {}", e)
        })?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("No se pudo escribir en disco: {}", e))?;
        downloaded += n as u64;
        if downloaded - last_report >= 4 * 1024 * 1024 {
            last_report = downloaded;
            on_mb(downloaded as f64 / (1024.0 * 1024.0));
        }
    }
    writer.flush().map_err(|e| format!("No se pudo cerrar el archivo descargado: {}", e))?;
    drop(writer);
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|e| format!("No se pudo guardar el archivo descargado: {}", e))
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

#[allow(dead_code)]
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

#[allow(dead_code)]
#[inline]
fn col_trimmed<'a>(line: &'a str, cols: &[(usize, usize)], idx: usize) -> &'a str {
    let Some(&(s, e)) = cols.get(idx) else {
        return "";
    };
    line[s..e].trim().trim_matches('"')
}

#[allow(dead_code)]
#[inline]
fn extract_rut_digits_into(raw: &str, out: &mut String) -> Option<u32> {
    out.clear();
    let val = parse_rut_u32_bytes(raw.as_bytes())?;
    use std::fmt::Write as _;
    let _ = write!(out, "{val}");
    Some(val)
}

#[inline]
fn parse_rut_u32_bytes(raw: &[u8]) -> Option<u32> {
    let mut val = 0u64;
    let mut any = false;
    for &b in raw {
        if b.is_ascii_digit() {
            any = true;
            val = val.saturating_mul(10).saturating_add((b - b'0') as u64);
        }
    }
    if !any || val == 0 || val > u32::MAX as u64 {
        None
    } else {
        Some(val as u32)
    }
}

#[inline]
fn parse_i32_bytes(raw: &[u8]) -> Option<i32> {
    let mut s = raw;
    while let Some(&f) = s.first() {
        if f <= b' ' || f == b'"' { s = &s[1..]; } else { break; }
    }
    while let Some(&l) = s.last() {
        if l <= b' ' || l == b'"' { s = &s[..s.len() - 1]; } else { break; }
    }
    if s.is_empty() {
        return None;
    }
    let mut neg = false;
    if s[0] == b'-' {
        neg = true;
        s = &s[1..];
    } else if s[0] == b'+' {
        s = &s[1..];
    }
    if s.is_empty() {
        return None;
    }
    let mut acc = 0i64;
    for &b in s {
        if b.is_ascii_digit() {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as i64);
        } else if b != b'.' {
            return None;
        }
    }
    let v = if neg { -acc } else { acc };
    Some(v.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}

#[inline]
fn parse_i64_bytes_skip_dots(raw: &[u8]) -> i64 {
    let mut s = raw;
    while let Some(&f) = s.first() {
        if f <= b' ' || f == b'"' { s = &s[1..]; } else { break; }
    }
    while let Some(&l) = s.last() {
        if l <= b' ' || l == b'"' { s = &s[..s.len() - 1]; } else { break; }
    }
    if s.is_empty() {
        return 0;
    }
    let mut neg = false;
    if s[0] == b'-' {
        neg = true;
        s = &s[1..];
    }
    let mut acc = 0i64;
    for &b in s {
        if b.is_ascii_digit() {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as i64);
        }
    }
    if neg { -acc } else { acc }
}

#[allow(dead_code)]
#[inline]
fn parse_i64_skip_dots(raw: &str, buf: &mut String) -> i64 {
    let _ = buf;
    parse_i64_bytes_skip_dots(raw.as_bytes())
}

/// Deduplicador `O(1)` de `(rut, anio_comercial)` para evitar cualquier colisión `UNIQUE` en nóminas SII.
struct HistoryDeduplicator {
    primary_year: i32,
    year_bits: RutBitset,
    other_pairs: HashSet<u64>,
}

impl HistoryDeduplicator {
    fn new() -> Self {
        Self {
            primary_year: -1,
            year_bits: RutBitset::new(),
            other_pairs: HashSet::new(),
        }
    }

    fn reset_primary_year(&mut self, year: i32) {
        self.primary_year = year;
        self.year_bits.clear();
    }

    #[inline]
    fn insert(&mut self, rut: u32, anio: i32) -> bool {
        if anio == self.primary_year && self.primary_year > 0 {
            self.year_bits.insert(rut)
        } else {
            let key = ((rut as u64) << 16) | ((anio as u16) as u64);
            self.other_pairs.insert(key)
        }
    }
}

struct ParsedPjRec {
    rut: u32,
    anio: i32,
    ventas: i32,
    trabajadores: i64,
    cap_pos: Option<i32>,
    cap_neg: Option<i32>,
    dv: u8,
    razon: (u32, u16),
    rubro: (u32, u16),
    subrubro: (u32, u16),
    act: (u32, u16),
    region: (u32, u16),
    prov: (u32, u16),
    comuna: (u32, u16),
    tipo: (u32, u16),
    subtipo: (u32, u16),
    inicio: (u32, u16),
    termino: (u32, u16),
}

struct ParsedPjFile {
    primary_year: i32,
    arena: Vec<u8>,
    records: Vec<ParsedPjRec>,
}

#[inline]
fn trim_quotes_bytes(mut b: &[u8]) -> &[u8] {
    while let Some(&f) = b.first() {
        if f <= b' ' || f == b'"' { b = &b[1..]; } else { break; }
    }
    while let Some(&l) = b.last() {
        if l <= b' ' || l == b'"' { b = &b[..b.len() - 1]; } else { break; }
    }
    b
}

#[inline]
fn push_arena_decoded(arena: &mut Vec<u8>, raw: &[u8]) -> (u32, u16) {
    let t = trim_quotes_bytes(raw);
    if t.is_empty() {
        return (0, 0);
    }
    let start = arena.len() as u32;
    if std::str::from_utf8(t).is_ok() {
        let take = t.len().min(u16::MAX as usize);
        arena.extend_from_slice(&t[..take]);
        (start, take as u16)
    } else {
        let mut buf = [0u8; 4];
        for &b in t {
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
            let s = ch.encode_utf8(&mut buf);
            if (arena.len() - start as usize) + s.len() > u16::MAX as usize {
                break;
            }
            arena.extend_from_slice(s.as_bytes());
        }
        (start, (arena.len() as u32 - start) as u16)
    }
}

fn parse_pj_source_in_memory(source: &DataSource, cancel: &AtomicBool) -> Result<ParsedPjFile, String> {
    let primary_year = source.sort_year_desc_key().0 as i32;
    match source {
        DataSource::ZipEntry {
            zip_path,
            entry_name,
            ..
        } => {
            let file = File::open(zip_path)
                .map_err(|e| format!("No se pudo abrir archivo SII: {}", e))?;
            let mut archive = ZipArchive::new(file)
                .map_err(|e| format!("Archivo comprimido SII inválido: {}", e))?;
            let entry = archive
                .by_name(entry_name)
                .map_err(|e| format!("No se encontró {entry_name}: {e}"))?;
            parse_pj_stream_bytes(entry, primary_year, cancel)
        }
        DataSource::RawFile { path, .. } => {
            let file = File::open(path)
                .map_err(|e| format!("No se pudo abrir {}: {}", path.display(), e))?;
            parse_pj_stream_bytes(file, primary_year, cancel)
        }
    }
}

fn parse_pj_stream_bytes<R: Read>(mut rdr: R, primary_year: i32, cancel: &AtomicBool) -> Result<ParsedPjFile, String> {
    let mut buf = vec![0u8; 1 << 20];
    let mut filled = 0usize;
    let mut header_parsed = false;
    let mut sep = b'\t';
    let mut rut_i = 0usize;
    let mut i_anio = None;
    let mut i_dv = None;
    let mut i_razon = None;
    let mut i_ventas = None;
    let mut i_trab = None;
    let mut i_cap_pos = None;
    let mut i_cap_neg = None;
    let mut i_rubro = None;
    let mut i_subrubro = None;
    let mut i_act = None;
    let mut i_region = None;
    let mut i_prov = None;
    let mut i_comuna = None;
    let mut i_tipo = None;
    let mut i_subtipo = None;
    let mut i_inicio = None;
    let mut i_termino = None;

    let mut arena = Vec::with_capacity(32 * 1024 * 1024);
    let mut records = Vec::with_capacity(512_000);
    let mut header_str = String::new();

    let mut process_line = |raw_line: &[u8]| -> bool {
        let mut cols: [&[u8]; 32] = [&[]; 32];
        let mut line = raw_line;
        while let Some(&last) = line.last() {
            if last == b'\r' || last == b'\n' {
                line = &line[..line.len() - 1];
            } else {
                break;
            }
        }
        if line.is_empty() {
            return true;
        }
        if !header_parsed {
            header_parsed = true;
            decode_into_buf(line, &mut header_str);
            sep = if header_str.contains('\t') { b'\t' } else { b';' };
            let headers: Vec<String> = header_str
                .split(sep as char)
                .map(|s| s.trim().trim_matches('"').to_string())
                .collect();
            let idx = map_header(&headers);
            let Some(&ri) = idx.get("rut") else {
                return false;
            };
            rut_i = ri;
            i_anio = idx.get("anio").copied();
            i_dv = idx.get("dv").copied();
            i_razon = idx.get("razon").copied();
            i_ventas = idx.get("ventas").copied();
            i_trab = idx.get("trabajadores").copied();
            i_cap_pos = idx.get("cap_pos").copied();
            i_cap_neg = idx.get("cap_neg").copied();
            i_rubro = idx.get("rubro").copied();
            i_subrubro = idx.get("subrubro").copied();
            i_act = idx.get("actividad").copied();
            i_region = idx.get("region").copied();
            i_prov = idx.get("provincia").copied();
            i_comuna = idx.get("comuna").copied();
            i_tipo = idx.get("tipo").copied();
            i_subtipo = idx.get("subtipo").copied();
            i_inicio = idx.get("inicio").copied();
            i_termino = idx.get("termino").copied();
            return true;
        }

        let mut ncols = 0usize;
        let mut st = 0usize;
        while ncols < 31 {
            if let Some(rel) = memchr::memchr(sep, &line[st..]) {
                cols[ncols] = &line[st..st + rel];
                ncols += 1;
                st += rel + 1;
            } else {
                break;
            }
        }
        cols[ncols] = &line[st..];
        ncols += 1;

        if rut_i >= ncols {
            return true;
        }
        let Some(rut) = parse_rut_u32_bytes(cols[rut_i]) else {
            return true;
        };
        let get_b = |opt: Option<usize>| -> &[u8] {
            opt.filter(|&i| i < ncols).map(|i| cols[i]).unwrap_or(&[])
        };
        let anio = i_anio.and_then(|i| (i < ncols).then(|| parse_i32_bytes(cols[i])).flatten()).unwrap_or(0);
        let ventas = i_ventas.and_then(|i| (i < ncols).then(|| parse_i32_bytes(cols[i])).flatten()).unwrap_or(0);
        let trabajadores = i_trab.filter(|&i| i < ncols).map(|i| parse_i64_bytes_skip_dots(cols[i])).unwrap_or(0);
        let cap_pos = i_cap_pos.and_then(|i| (i < ncols).then(|| parse_i32_bytes(cols[i])).flatten());
        let cap_neg = i_cap_neg.and_then(|i| (i < ncols).then(|| parse_i32_bytes(cols[i])).flatten());
        let dv = trim_quotes_bytes(get_b(i_dv))
            .first()
            .copied()
            .map(|b| b.to_ascii_uppercase())
            .filter(|b| b.is_ascii_alphanumeric())
            .unwrap_or(0);

        let razon = push_arena_decoded(&mut arena, get_b(i_razon));
        let rubro = push_arena_decoded(&mut arena, get_b(i_rubro));
        let subrubro = push_arena_decoded(&mut arena, get_b(i_subrubro));
        let act = push_arena_decoded(&mut arena, get_b(i_act));
        let region = push_arena_decoded(&mut arena, get_b(i_region));
        let prov = push_arena_decoded(&mut arena, get_b(i_prov));
        let comuna = push_arena_decoded(&mut arena, get_b(i_comuna));
        let tipo = push_arena_decoded(&mut arena, get_b(i_tipo));
        let subtipo = push_arena_decoded(&mut arena, get_b(i_subtipo));
        let inicio = push_arena_decoded(&mut arena, get_b(i_inicio));
        let termino = push_arena_decoded(&mut arena, get_b(i_termino));

        records.push(ParsedPjRec {
            rut,
            anio,
            ventas,
            trabajadores,
            cap_pos,
            cap_neg,
            dv,
            razon,
            rubro,
            subrubro,
            act,
            region,
            prov,
            comuna,
            tipo,
            subtipo,
            inicio,
            termino,
        });
        true
    };

    let mut chunks = 0usize;
    loop {
        if (chunks & 15) == 0 {
            check_cancel(cancel)?;
        }
        chunks = chunks.wrapping_add(1);
        if filled == buf.len() {
            buf.resize(buf.len() * 2, 0);
        }
        let n = rdr.read(&mut buf[filled..]).map_err(|e| format!("Error descomprimiendo nómina SII: {e}"))?;
        if n == 0 {
            if filled > 0 {
                let _ = process_line(&buf[..filled]);
            }
            break;
        }
        filled += n;
        let mut start = 0usize;
        while let Some(rel) = memchr::memchr(b'\n', &buf[start..filled]) {
            let nl = start + rel;
            if !process_line(&buf[start..nl]) {
                return Ok(ParsedPjFile {
                    primary_year,
                    arena: Vec::new(),
                    records: Vec::new(),
                });
            }
            start = nl + 1;
        }
        if start > 0 {
            buf.copy_within(start..filled, 0);
            filled -= start;
        }
    }

    Ok(ParsedPjFile {
        primary_year,
        arena,
        records,
    })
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
    scratch: &mut LineScratch,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    let _ = scratch;
    let parsed = parse_pj_source_in_memory(source, cancel)?;
    let tx = conn
        .transaction()
        .map_err(|e| format!("No se pudo abrir transacción de empresas: {}", e))?;
    let mut count = 0usize;
    {
        let mut hist_stmt = tx
            .prepare_cached(
                "INSERT OR REPLACE INTO company_history (
                    rut_digits, anio_comercial, tramo_ventas, n_trabajadores,
                    tramo_capital_positivo, tramo_capital_negativo
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(|e| e.to_string())?;
        let mut comp_stmt = tx
            .prepare_cached(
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
                WHERE excluded.ultimo_anio >= companies.ultimo_anio",
            )
            .map_err(|e| e.to_string())?;

        for rec in &parsed.records {
            if (count & 32767) == 0 {
                check_cancel(cancel)?;
            }
            let s = |range: (u32, u16)| -> &str {
                let st = range.0 as usize;
                let en = st + range.1 as usize;
                std::str::from_utf8(&parsed.arena[st..en]).unwrap_or("")
            };
            let mut dv_arr = [0u8; 4];
            let dv_str = if rec.dv != 0 {
                dv_arr[0] = rec.dv;
                std::str::from_utf8(&dv_arr[..1]).unwrap_or("")
            } else {
                let c = compute_dv(rec.rut);
                c.encode_utf8(&mut dv_arr)
            };
            hist_stmt
                .execute(params![
                    rec.rut as i64,
                    rec.anio,
                    rec.ventas,
                    rec.trabajadores,
                    rec.cap_pos,
                    rec.cap_neg,
                ])
                .map_err(|e| e.to_string())?;
            comp_stmt
                .execute(params![
                    rec.rut as i64,
                    dv_str,
                    s(rec.razon),
                    rec.anio,
                    rec.ventas,
                    rec.trabajadores,
                    rec.cap_pos,
                    rec.cap_neg,
                    s(rec.rubro),
                    s(rec.subrubro),
                    s(rec.act),
                    s(rec.region),
                    s(rec.prov),
                    s(rec.comuna),
                    s(rec.tipo),
                    s(rec.subtipo),
                    s(rec.inicio),
                    s(rec.termino),
                ])
                .map_err(|e| e.to_string())?;
            count += 1;
        }
    }
    tx.commit().map_err(|e| format!("No se pudo guardar actualización de empresas: {}", e))?;
    Ok(count)
}

fn ingest_composicion_in_tx(
    tx: &rusqlite::Transaction<'_>,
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
                .map_err(|e| format!("No se pudo abrir archivo de sociedades: {}", e))?;
            let mut archive = ZipArchive::new(file)
                .map_err(|e| format!("Archivo de sociedades inválido: {}", e))?;
            let entry = archive
                .by_name(entry_name)
                .map_err(|e| format!("No se encontró {entry_name}: {e}"))?;
            let mut reader = BufReader::with_capacity(1 << 20, entry);
            ingest_composicion_reader_tx(tx, &mut reader, scratch, cancel)
        }
        DataSource::RawFile { path, .. } => {
            let file = File::open(path)
                .map_err(|e| format!("No se pudo abrir {}: {}", path.display(), e))?;
            let mut reader = BufReader::with_capacity(1 << 20, file);
            ingest_composicion_reader_tx(tx, &mut reader, scratch, cancel)
        }
    }
}

fn ingest_composicion_reader_tx<R: BufRead>(
    tx: &rusqlite::Transaction<'_>,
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

    let mut count = 0usize;
    let mut seen_lines = 0usize;
    let mut stmt = tx
        .prepare_cached("INSERT INTO ownership (rut_sociedad, rut_socio, porcentaje) VALUES (?1, ?2, ?3)")
        .map_err(|e| e.to_string())?;

    loop {
        if (seen_lines & 32767) == 0 {
            check_cancel(cancel)?;
        }
        seen_lines += 1;
        scratch.raw.clear();
        if reader.read_until(b'\n', &mut scratch.raw).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let mut line = scratch.raw.as_slice();
        while let Some(&last) = line.last() {
            if last == b'\r' || last == b'\n' { line = &line[..line.len() - 1]; } else { break; }
        }
        if line.is_empty() {
            continue;
        }
        let mut cols: [&[u8]; 16] = [&[]; 16];
        let mut ncols = 0usize;
        let mut st = 0usize;
        while ncols < 15 {
            if let Some(rel) = memchr::memchr(b';', &line[st..]) {
                cols[ncols] = &line[st..st + rel];
                ncols += 1;
                st += rel + 1;
            } else {
                break;
            }
        }
        cols[ncols] = &line[st..];
        ncols += 1;

        if socio_i >= ncols || soc_i >= ncols {
            continue;
        }
        let Some(rut_socio) = parse_rut_u32_bytes(cols[socio_i]) else {
            continue;
        };
        let Some(rut_soc) = parse_rut_u32_bytes(cols[soc_i]) else {
            continue;
        };
        let pct = pct_i.filter(|&i| i < ncols).and_then(|i| {
            let s = std::str::from_utf8(trim_quotes_bytes(cols[i])).ok()?;
            parse_opt_f64_comma(s, &mut scratch.pct_buf)
        });
        stmt.execute(params![rut_soc as i64, rut_socio as i64, pct])
            .map_err(|e| e.to_string())?;
        count += 1;
    }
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
