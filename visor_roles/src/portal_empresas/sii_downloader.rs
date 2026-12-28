//! Native Rust downloader & bulk ingester for SII public company datasets (2005–2024).
//!
//! Uses only `ureq 2.12`, `zip`, and `rusqlite 0.32` (zero extra crates, zero `tokio`).
//! Includes cooperative cancellation (`Arc<AtomicBool>`) and automatic rebuild of the
//! SoA + CSR binary cache (`data/portal_chile_graph.bin`).

use crate::portal_empresas::db::DetailDatabase;
use crate::portal_empresas::graph_index::{db_signature, GraphIndex};
use crate::portal_empresas::models::compute_dv;
use rusqlite::params;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use zip::ZipArchive;

#[allow(dead_code)]
pub const SII_DATA_DIR: &str = "data/empresas_sii";
pub const COMPOSICION_URL: &str = "https://www.sii.cl/sobre_el_sii/composicion_sociedades.zip";

pub const EMPRESAS_URLS: &[(&str, &str)] = &[
    ("PUB_EMPRESAS_PJ_2020_A_2024.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2020_A_2024.zip"),
    ("PUB_EMPRESAS_PJ_2015_A_2019.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2015_A_2019.zip"),
    ("PUB_EMPRESAS_PJ_2010_A_2014.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2010_A_2014.zip"),
    ("PUB_EMPRESAS_PJ_2005_A_2009.zip", "https://www.sii.cl/estadisticas/nominas/PUB_EMPRESAS_PJ_2005_A_2009.zip"),
];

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

pub fn download_and_ingest(
    db_path: &Path,
    cache_path: &Path,
    sii_dir: &Path,
    force_redownload: bool,
    tx: Option<Sender<IngestMessage>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let temp_dir = sii_dir.join("empresas_pj_temp");
    fs::create_dir_all(&temp_dir).map_err(|e| format!("Error creando {}: {}", temp_dir.display(), e))?;

    let agent = ureq::builder()
        .timeout(std::time::Duration::from_secs(180))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) VisorRolesRust/3.1")
        .build();

    let comp_csv = sii_dir.join("composicion_sociedades.csv");
    if !comp_csv.exists() || force_redownload {
        check_cancel(&cancel)?;
        let zip_path = sii_dir.join("composicion_sociedades.zip");
        if !zip_path.exists() || force_redownload {
            send(&tx, "Descargando composicion_sociedades.zip...", 0.04);
            download_file(&agent, COMPOSICION_URL, &zip_path, &cancel)?;
        }
        send(&tx, "Extrayendo composicion_sociedades.zip...", 0.06);
        extract_zip(&zip_path, sii_dir, force_redownload)?;
    }

    let total_zips = EMPRESAS_URLS.len();
    for (idx, (filename, url)) in EMPRESAS_URLS.iter().enumerate() {
        check_cancel(&cancel)?;
        let zip_path = sii_dir.join(filename);
        let frac = 0.08 + (idx as f32 / total_zips as f32) * 0.28;
        if !zip_path.exists() || force_redownload {
            send(&tx, format!("Descargando {}...", filename), frac);
            download_file(&agent, url, &zip_path, &cancel)?;
        }
        send(&tx, format!("Extrayendo {}...", filename), frac + 0.03);
        extract_zip(&zip_path, &temp_dir, force_redownload)?;
    }

    ingest_local_dir(db_path, cache_path, sii_dir, tx, cancel)
}

pub fn ingest_local_dir(
    db_path: &Path,
    cache_path: &Path,
    sii_dir: &Path,
    tx: Option<Sender<IngestMessage>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let temp_dir = sii_dir.join("empresas_pj_temp");
    let mut data_files = Vec::new();
    collect_files(&temp_dir, &mut data_files);

    // Si solo existen los ZIPs compactos (sin los TXT extraídos), extraerlos automáticamente
    if data_files.is_empty() {
        fs::create_dir_all(&temp_dir)
            .map_err(|e| format!("Error creando {}: {}", temp_dir.display(), e))?;
        for (idx, (filename, _)) in EMPRESAS_URLS.iter().enumerate() {
            let zip_path = sii_dir.join(filename);
            if zip_path.exists() {
                check_cancel(&cancel)?;
                let frac = 0.06 + (idx as f32 / EMPRESAS_URLS.len() as f32) * 0.22;
                send(&tx, format!("Extrayendo {}...", filename), frac);
                extract_zip(&zip_path, &temp_dir, false)?;
            }
        }
        collect_files(&temp_dir, &mut data_files);
    }
    let comp_csv = sii_dir.join("composicion_sociedades.csv");
    let comp_zip = sii_dir.join("composicion_sociedades.zip");
    if !comp_csv.exists() && comp_zip.exists() {
        check_cancel(&cancel)?;
        send(&tx, "Extrayendo composicion_sociedades.zip...", 0.30);
        extract_zip(&comp_zip, sii_dir, false)?;
    }

    data_files.sort();
    if data_files.is_empty() {
        return Err(format!(
            "No se encontraron archivos TXT/CSV ni ZIPs en {}. Descarga primero las bases del SII.",
            sii_dir.display()
        ));
    }

    let mut db = DetailDatabase::open_rw(db_path)?;
    db.raw_conn_mut()
        .execute_batch("PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; PRAGMA cache_size = -128000;")
        .map_err(|e| format!("Error configurando SQLite para ingesta: {}", e))?;

    db.raw_conn_mut()
        .execute_batch("DELETE FROM companies; DELETE FROM company_history; DELETE FROM ownership;")
        .map_err(|e| format!("Error limpiando tablas previas: {}", e))?;

    let total_files = data_files.len();
    for (i, filepath) in data_files.iter().enumerate() {
        check_cancel(&cancel)?;
        let fname = filepath.file_name().and_then(|s| s.to_str()).unwrap_or("archivo");
        let frac = 0.34 + (i as f32 / total_files as f32) * 0.46;
        send(&tx, format!("Procesando {} ({}/{})...", fname, i + 1, total_files), frac);
        ingest_pj_file(db.raw_conn_mut(), filepath, &cancel)?;
    }

    if comp_csv.exists() {
        check_cancel(&cancel)?;
        send(&tx, "Ingestando composición de sociedades...", 0.83);
        ingest_composicion_csv(db.raw_conn_mut(), &comp_csv, &cancel)?;
    }

    db.raw_conn_mut()
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
        .map_err(|e| format!("Error restaurando WAL: {}", e))?;
    drop(db);

    check_cancel(&cancel)?;
    send(&tx, "Construyendo índice binario SoA + grafo CSR...", 0.88);
    let idx = GraphIndex::build_from_sqlite(db_path, |msg, f| {
        send(&tx, msg, 0.88 + f * 0.10);
    })?;
    let (sz, mt) = db_signature(db_path)?;
    idx.save_binary(cache_path, sz, mt)?;

    let summary = format!(
        "Listo: {} nodos · {} aristas societarias",
        idx.node_count(),
        idx.edge_count()
    );
    send(&tx, &summary, 1.0);
    if let Some(t) = tx {
        let _ = t.send(IngestMessage::Finished { message: summary });
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Operación cancelada por el usuario.".into())
    } else {
        Ok(())
    }
}

fn download_file(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("Error descargando {}: {}", url, e))?;
    let mut reader = resp.into_reader();
    let mut file = File::create(dest).map_err(|e| format!("Error creando {}: {}", dest.display(), e))?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let n = reader.read(&mut buf).map_err(|e| format!("Error leyendo red: {}", e))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("Error escribiendo disco: {}", e))?;
    }
    Ok(())
}

fn extract_zip(zip_path: &Path, out_dir: &Path, overwrite: bool) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| format!("Error abriendo ZIP: {}", e))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("ZIP inválido: {}", e))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("Error entrada ZIP: {}", e))?;
        if entry.is_dir() {
            continue;
        }
        let Some(name) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = out_dir.join(name);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Error creando dir: {}", e))?;
        }
        if overwrite || !out_path.exists() {
            let mut outfile = File::create(&out_path).map_err(|e| format!("Error extrayendo: {}", e))?;
            std::io::copy(&mut entry, &mut outfile).map_err(|e| format!("Error copiando ZIP: {}", e))?;
        }
    }
    Ok(())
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

/// Prefer valid UTF-8; fall back to Windows-1252 single-byte mapping for legacy SII TXT files.
fn decode_text(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let mut out = String::with_capacity(bytes.len());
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
    out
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

fn ingest_pj_file(
    conn: &mut rusqlite::Connection,
    path: &Path,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    let file = File::open(path).map_err(|e| format!("Error abriendo {}: {}", path.display(), e))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut raw_line = Vec::with_capacity(1024);

    if reader.read_until(b'\n', &mut raw_line).map_err(|e| e.to_string())? == 0 {
        return Ok(0);
    }
    let header_str = decode_text(&raw_line);
    let sep = if header_str.contains('\t') { '\t' } else { ';' };
    let headers: Vec<String> = header_str
        .trim_end_matches(&['\r', '\n'][..])
        .split(sep)
        .map(|s| s.trim().trim_matches('"').to_string())
        .collect();
    let idx = map_header(&headers);
    let Some(&rut_i) = idx.get("rut") else {
        return Ok(0);
    };

    let tx = conn.transaction().map_err(|e| format!("Error tx SQLite: {}", e))?;
    let mut count = 0usize;

    {
        let mut hist_stmt = tx
            .prepare_cached(
                "INSERT OR REPLACE INTO company_history (
                    rut_digits, anio_comercial, tramo_ventas, n_trabajadores,
                    tramo_capital_positivo, tramo_capital_negativo,
                    rubro, actividad_economica, region, comuna
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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

        loop {
            if (count & 16383) == 0 {
                check_cancel(cancel)?;
            }
            raw_line.clear();
            if reader.read_until(b'\n', &mut raw_line).map_err(|e| e.to_string())? == 0 {
                break;
            }
            let line = decode_text(&raw_line);
            let line = line.trim_end_matches(&['\r', '\n'][..]);
            if line.is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split(sep).collect();
            let get = |key: &str| -> &str {
                idx.get(key)
                    .and_then(|&i| cols.get(i))
                    .map(|s| s.trim().trim_matches('"'))
                    .unwrap_or("")
            };

            let rut_raw = cols.get(rut_i).map(|s| s.trim().trim_matches('"')).unwrap_or("");
            let rut_digits: String = rut_raw.chars().filter(|c| c.is_ascii_digit()).collect();
            let Ok(rut_u32) = rut_digits.parse::<u32>() else {
                continue;
            };

            let dv_raw = get("dv");
            let dv = if dv_raw.is_empty() {
                compute_dv(rut_u32).to_string()
            } else {
                dv_raw.to_uppercase()
            };
            let anio: i32 = get("anio").parse().unwrap_or(0);
            let ventas: i32 = get("ventas").parse().unwrap_or(0);
            let trabajadores: i64 = get("trabajadores").replace('.', "").parse().unwrap_or(0);
            let cap_pos: Option<i32> = get("cap_pos").parse().ok();
            let cap_neg: Option<i32> = get("cap_neg").parse().ok();

            hist_stmt
                .execute(params![
                    rut_digits,
                    anio,
                    ventas,
                    trabajadores,
                    cap_pos,
                    cap_neg,
                    get("rubro"),
                    get("actividad"),
                    get("region"),
                    get("comuna")
                ])
                .map_err(|e| e.to_string())?;

            comp_stmt
                .execute(params![
                    rut_digits,
                    dv,
                    get("razon"),
                    anio,
                    ventas,
                    trabajadores,
                    cap_pos,
                    cap_neg,
                    get("rubro"),
                    get("subrubro"),
                    get("actividad"),
                    get("region"),
                    get("provincia"),
                    get("comuna"),
                    get("tipo"),
                    get("subtipo"),
                    get("inicio"),
                    get("termino")
                ])
                .map_err(|e| e.to_string())?;

            count += 1;
        }
    }

    tx.commit().map_err(|e| format!("Error commit SQLite: {}", e))?;
    Ok(count)
}

fn ingest_composicion_csv(
    conn: &mut rusqlite::Connection,
    path: &Path,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    let file = File::open(path).map_err(|e| format!("Error abriendo {}: {}", path.display(), e))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut raw_line = Vec::with_capacity(512);

    if reader.read_until(b'\n', &mut raw_line).map_err(|e| e.to_string())? == 0 {
        return Ok(0);
    }
    let header_str = decode_text(&raw_line);
    let headers: Vec<String> = header_str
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
            if (count & 16383) == 0 {
                check_cancel(cancel)?;
            }
            raw_line.clear();
            if reader.read_until(b'\n', &mut raw_line).map_err(|e| e.to_string())? == 0 {
                break;
            }
            let line = decode_text(&raw_line);
            let cols: Vec<&str> = line.trim_end_matches(&['\r', '\n'][..]).split(';').collect();
            let rut_soc: String = cols
                .get(soc_i)
                .unwrap_or(&"")
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            let rut_socio: String = cols
                .get(socio_i)
                .unwrap_or(&"")
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            if rut_soc.is_empty() || rut_socio.is_empty() {
                continue;
            }
            let pct: Option<f64> = pct_i
                .and_then(|i| cols.get(i))
                .and_then(|s| s.trim().replace(',', ".").parse::<f64>().ok());
            stmt.execute(params![rut_soc, rut_socio, pct])
                .map_err(|e| e.to_string())?;
            count += 1;
        }
    }
    tx.commit().map_err(|e| format!("Error commit ownership: {}", e))?;
    Ok(count)
}
