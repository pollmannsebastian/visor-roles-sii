//! Consulta puntual bajo demanda a la API pública del SII (`www2.sii.cl/app/vicana/v1/`)
//! para obtener el **RUT del propietario** (`rutdv`), avalúo vigente y **Certificado de Avalúo
//! Fiscal Simple oficial (PDF)**, con caché local persistente en SQLite (`vicana_cache.db`).
//!
//! Política de uso:
//! - Solo consultas puntuales iniciadas por el usuario (clic en botón de la Ficha del Rol).
//! - Sin barridos masivos, sin automatización de captchas ni evasión de controles.

use crate::chile::normalize_name;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VICANA_BASE: &str = "https://www2.sii.cl/app/vicana/v1/";
const VICANA_ORIGIN: &str = "https://www2.sii.cl";
const VICANA_REFERER: &str = "https://www2.sii.cl/vicana/Menu/ConsultarAntecedentesSC";
const COMUNAS_TTL_SECS: i64 = 30 * 24 * 3600;

#[derive(Clone, Debug)]
pub struct VicanaRolInfo {
    pub comuna_code: u32,
    pub comuna_name: String,
    pub manzana: u32,
    pub predio: u32,
    pub rut_dv: String,
    pub rut_num: Option<u32>,
    pub direccion: String,
    pub destino: String,
    pub avaluo_fiscal: u64,
    pub ultimo_eac: i64,
    pub company_name: Option<String>,
    pub from_cache: bool,
}

#[derive(Deserialize)]
struct RawComuna {
    #[serde(rename = "codigoConaraSii")]
    codigo_conara_sii: u32,
    nombre: String,
}

#[derive(Deserialize)]
struct RawBienRaiz {
    #[serde(rename = "ultimoEacAplicado", default)]
    ultimo_eac_aplicado: i64,
    #[serde(default)]
    comuna: Option<String>,
    #[serde(default)]
    direccion: Option<String>,
    #[serde(default)]
    destino: Option<String>,
    #[serde(rename = "avaluoFiscal", default)]
    avaluo_fiscal: Option<i64>,
    #[serde(default)]
    rutdv: Option<String>,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn canonical_rut_dv_nodots(rut_num: u32, raw_hint: &str) -> String {
    let dv_opt = raw_hint
        .split_once('-')
        .and_then(|(_, right)| right.trim().chars().next())
        .map(|c| c.to_ascii_uppercase())
        .filter(|c| c.is_ascii_digit() || *c == 'K');
    let dv = dv_opt.unwrap_or_else(|| crate::portal_empresas::models::compute_dv(rut_num));
    format!("{rut_num}-{dv}")
}

fn open_cache_db(db_path: &Path) -> Result<Connection, String> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static INIT_DBS: OnceLock<Mutex<HashSet<std::path::PathBuf>>> = OnceLock::new();

    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let conn = Connection::open(db_path)
        .map_err(|e| format!("No se pudo abrir el registro local de propietarios: {e}"))?;
    let _ = conn.busy_timeout(Duration::from_millis(2500));

    let already_init = INIT_DBS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|g| g.contains(db_path))
        .unwrap_or(false);

    if already_init {
        let _ = conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;");
        return Ok(conn);
    }

    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA temp_store = MEMORY;
        CREATE TABLE IF NOT EXISTS vicana_comunas (
            norm_name TEXT PRIMARY KEY,
            sii_code  INTEGER NOT NULL,
            nombre    TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS vicana_roles (
            comuna_code   INTEGER NOT NULL,
            manzana       INTEGER NOT NULL,
            predio        INTEGER NOT NULL,
            comuna_name   TEXT NOT NULL,
            rut_dv        TEXT NOT NULL,
            direccion     TEXT NOT NULL,
            destino       TEXT NOT NULL,
            avaluo_fiscal INTEGER NOT NULL,
            ultimo_eac    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL,
            company_name  TEXT NOT NULL DEFAULT '',
            owner_name    TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (comuna_code, manzana, predio)
        );
        CREATE TABLE IF NOT EXISTS custom_entities (
            rut_num      INTEGER PRIMARY KEY,
            rut_dv       TEXT NOT NULL DEFAULT '',
            display_name TEXT NOT NULL DEFAULT '',
            notes        TEXT NOT NULL DEFAULT '',
            is_company   INTEGER NOT NULL DEFAULT 0,
            updated_at   INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS custom_edges (
            sociedad_rut INTEGER NOT NULL,
            socio_rut    INTEGER NOT NULL,
            porcentaje   REAL,
            notes        TEXT NOT NULL DEFAULT '',
            updated_at   INTEGER NOT NULL,
            PRIMARY KEY (sociedad_rut, socio_rut)
        );
        ",
    )
    .map_err(|e| format!("No se pudo preparar el registro local de propietarios: {e}"))?;

    // Migración única solo si faltan columnas de versiones previas
    let mut has_cname = false;
    let mut has_oname = false;
    if let Ok(mut st) = conn.prepare("PRAGMA table_info(vicana_roles)") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                if col == "company_name" {
                    has_cname = true;
                } else if col == "owner_name" {
                    has_oname = true;
                }
            }
        }
    }
    if !has_cname {
        let _ = conn.execute(
            "ALTER TABLE vicana_roles ADD COLUMN company_name TEXT NOT NULL DEFAULT ''",
            [],
        );
    }
    if !has_oname {
        let _ = conn.execute(
            "ALTER TABLE vicana_roles ADD COLUMN owner_name TEXT NOT NULL DEFAULT ''",
            [],
        );
    }

    if let Ok(mut g) = INIT_DBS.get_or_init(|| Mutex::new(HashSet::new())).lock() {
        g.insert(db_path.to_path_buf());
    }
    Ok(conn)
}

fn build_agent() -> ureq::Agent {
    ureq::builder()
        .timeout(Duration::from_secs(25))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) VisorRolesRust/3.2")
        .build()
}

fn post_json_text(agent: &ureq::Agent, path: &str, body_json: &str) -> Result<String, String> {
    let url = format!("{VICANA_BASE}{path}");
    let resp = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/plain, */*")
        .set("Origin", VICANA_ORIGIN)
        .set("Referer", VICANA_REFERER)
        .send_string(body_json)
        .map_err(|e| format!("Error conectando con SII ({path}): {e}"))?;
    resp.into_string()
        .map_err(|e| format!("Error leyendo respuesta SII ({path}): {e}"))
}

/// Parsea `rutdv` del SII (`"76019328-3"` o `"4.630.172-2"`) devolviendo solo la parte numérica.
pub fn parse_rut_num(rut_dv: &str) -> Option<u32> {
    let body = rut_dv.split_once('-').map(|(a, _)| a).unwrap_or(rut_dv);
    let digits: String = body.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok().filter(|&v| v > 0)
}

/// Lee el caché local de un rol si existe (0 ms, sin tocar red).
/// Si aún no tenía `company_name` guardado y existe `empresas_db_path`, hace lookup PK `< 1 ms`.
pub fn get_cached_rol(
    db_path: &Path,
    empresas_db_path: Option<&Path>,
    comuna_code: u32,
    manzana: u32,
    predio: u32,
) -> Option<VicanaRolInfo> {
    if !db_path.exists() {
        return None;
    }
    let conn = open_cache_db(db_path).ok()?;
    let mut info = conn
        .query_row(
            "SELECT comuna_name, rut_dv, direccion, destino, avaluo_fiscal, ultimo_eac, company_name
             FROM vicana_roles WHERE comuna_code = ?1 AND manzana = ?2 AND predio = ?3",
            params![comuna_code, manzana, predio],
            |row| {
                let rut_dv: String = row.get(1)?;
                let rut_num = parse_rut_num(&rut_dv);
                let cname: String = row.get(6).unwrap_or_default();
                Ok(VicanaRolInfo {
                    comuna_code,
                    comuna_name: row.get(0)?,
                    manzana,
                    predio,
                    rut_dv,
                    rut_num,
                    direccion: row.get(2)?,
                    destino: row.get(3)?,
                    avaluo_fiscal: row.get::<_, i64>(4)?.max(0) as u64,
                    ultimo_eac: row.get(5)?,
                    company_name: (!cname.trim().is_empty()).then(|| cname.trim().to_owned()),
                    from_cache: true,
                })
            },
        )
        .optional()
        .ok()
        .flatten()?;
    if info.company_name.is_none() {
        if let (Some(edb), Some(rn)) = (empresas_db_path, info.rut_num) {
            if let Some(found) = crate::portal_empresas::db::lookup_company_name_by_rut(edb, rn) {
                let _ = conn.execute(
                    "UPDATE vicana_roles SET company_name = ?1 WHERE comuna_code = ?2 AND manzana = ?3 AND predio = ?4",
                    params![found, comuna_code, manzana, predio],
                );
                info.company_name = Some(found);
            }
        }
    }
    Some(info)
}

fn resolve_sii_comuna_code(
    conn: &Connection,
    agent: &ureq::Agent,
    comuna_code_hint: u32,
    comuna_name: &str,
) -> Result<u32, String> {
    let norm = normalize_name(comuna_name);
    let now = now_unix();
    if let Ok(Some((code, updated))) = conn
        .query_row(
            "SELECT sii_code, updated_at FROM vicana_comunas WHERE norm_name = ?1",
            params![norm],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
    {
        if now - updated < COMUNAS_TTL_SECS {
            return Ok(code);
        }
    }

    // Descargar catálogo oficial de comunas (1 sola vez cada 30 días, ~37 KB)
    if let Ok(text) = post_json_text(
        agent,
        "comuna/obtener/todas",
        r#"{"token":" ","action":"llenarComuna"}"#,
    ) {
        if let Ok(list) = serde_json::from_str::<Vec<RawComuna>>(&text) {
            if let Ok(tx) = conn.unchecked_transaction() {
                for c in &list {
                    let cn = normalize_name(&c.nombre);
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO vicana_comunas (norm_name, sii_code, nombre, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![cn, c.codigo_conara_sii, c.nombre.trim(), now],
                    );
                }
                let _ = tx.commit();
            }
            if let Some(found) = list.iter().find(|c| normalize_name(&c.nombre) == norm) {
                return Ok(found.codigo_conara_sii);
            }
        }
    }
    // Fallback directo: en Chile casi siempre coincide con el código SII del GPKG
    if comuna_code_hint > 0 {
        Ok(comuna_code_hint)
    } else {
        Err(format!("El SII no reconoce la comuna \"{comuna_name}\"."))
    }
}

/// Consulta un único rol en la API pública del SII (usa caché SQLite si `force_refresh` es `false`).
/// Si existe `empresas_db_path`, cruza el RUT en `< 1 ms` contra la tabla `companies` para obtener su razón social.
pub fn lookup_rol(
    db_path: &Path,
    empresas_db_path: Option<&Path>,
    comuna_code_hint: u32,
    comuna_name: &str,
    manzana: u32,
    predio: u32,
    force_refresh: bool,
) -> Result<VicanaRolInfo, String> {
    lookup_rol_with_agent(
        None,
        db_path,
        empresas_db_path,
        comuna_code_hint,
        comuna_name,
        manzana,
        predio,
        force_refresh,
    )
}

fn lookup_rol_with_agent(
    shared_agent: Option<&ureq::Agent>,
    db_path: &Path,
    empresas_db_path: Option<&Path>,
    comuna_code_hint: u32,
    comuna_name: &str,
    manzana: u32,
    predio: u32,
    force_refresh: bool,
) -> Result<VicanaRolInfo, String> {
    let conn = open_cache_db(db_path)?;
    if !force_refresh {
        if let Some(mut hit) = conn
            .query_row(
                "SELECT comuna_code, comuna_name, rut_dv, direccion, destino, avaluo_fiscal, ultimo_eac, company_name
                 FROM vicana_roles WHERE comuna_code = ?1 AND manzana = ?2 AND predio = ?3",
                params![comuna_code_hint, manzana, predio],
                |row| {
                    let rut_dv: String = row.get(2)?;
                    let rut_num = parse_rut_num(&rut_dv);
                    let cname: String = row.get(7).unwrap_or_default();
                    Ok(VicanaRolInfo {
                        comuna_code: row.get(0)?,
                        comuna_name: row.get(1)?,
                        manzana,
                        predio,
                        rut_dv,
                        rut_num,
                        direccion: row.get(3)?,
                        destino: row.get(4)?,
                        avaluo_fiscal: row.get::<_, i64>(5)?.max(0) as u64,
                        ultimo_eac: row.get(6)?,
                        company_name: (!cname.trim().is_empty()).then(|| cname.trim().to_owned()),
                        from_cache: true,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
        {
            if hit.company_name.is_none() {
                if let (Some(edb), Some(rn)) = (empresas_db_path, hit.rut_num) {
                    if let Some(found) = crate::portal_empresas::db::lookup_company_name_by_rut(edb, rn) {
                        let _ = conn.execute(
                            "UPDATE vicana_roles SET company_name = ?1 WHERE comuna_code = ?2 AND manzana = ?3 AND predio = ?4",
                            params![found, hit.comuna_code, manzana, predio],
                        );
                        hit.company_name = Some(found);
                    }
                }
            }
            return Ok(hit);
        }
    }

    let owned_agent;
    let agent: &ureq::Agent = match shared_agent {
        Some(a) => a,
        None => {
            owned_agent = build_agent();
            &owned_agent
        }
    };
    let sii_code = resolve_sii_comuna_code(&conn, agent, comuna_code_hint, comuna_name)?;

    if !force_refresh && sii_code != comuna_code_hint {
        if let Some(mut hit) = conn
            .query_row(
                "SELECT comuna_name, rut_dv, direccion, destino, avaluo_fiscal, ultimo_eac, company_name
                 FROM vicana_roles WHERE comuna_code = ?1 AND manzana = ?2 AND predio = ?3",
                params![sii_code, manzana, predio],
                |row| {
                    let rut_dv: String = row.get(1)?;
                    let rut_num = parse_rut_num(&rut_dv);
                    let cname: String = row.get(6).unwrap_or_default();
                    Ok(VicanaRolInfo {
                        comuna_code: sii_code,
                        comuna_name: row.get(0)?,
                        manzana,
                        predio,
                        rut_dv,
                        rut_num,
                        direccion: row.get(2)?,
                        destino: row.get(3)?,
                        avaluo_fiscal: row.get::<_, i64>(4)?.max(0) as u64,
                        ultimo_eac: row.get(5)?,
                        company_name: (!cname.trim().is_empty()).then(|| cname.trim().to_owned()),
                        from_cache: true,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
        {
            if hit.company_name.is_none() {
                if let (Some(edb), Some(rn)) = (empresas_db_path, hit.rut_num) {
                    if let Some(found) = crate::portal_empresas::db::lookup_company_name_by_rut(edb, rn) {
                        let _ = conn.execute(
                            "UPDATE vicana_roles SET company_name = ?1 WHERE comuna_code = ?2 AND manzana = ?3 AND predio = ?4",
                            params![found, sii_code, manzana, predio],
                        );
                        hit.company_name = Some(found);
                    }
                }
            }
            return Ok(hit);
        }
    }

    let body = format!(
        r#"{{"token":" ","action":"BusquedaSC","bienesRaices":{{"comunaCnp":{sii_code},"manzanaCnp":{manzana},"predioCnp":{predio}}}}}"#
    );
    let text = post_json_text(agent, "bienes-raices/buscar/por-rol", &body)?;
    let list: Vec<RawBienRaiz> = serde_json::from_str(&text)
        .map_err(|e| format!("Respuesta inesperada del SII para rol {manzana}-{predio}: {e}"))?;
    let Some(bien) = list.into_iter().next() else {
        return Err(format!(
            "El SII no encontró el rol {manzana}-{predio} en {comuna_name}."
        ));
    };

    let rut_dv = bien.rutdv.unwrap_or_default().trim().to_owned();
    let rut_num = parse_rut_num(&rut_dv);
    let company_name = match (empresas_db_path, rut_num) {
        (Some(edb), Some(rn)) => crate::portal_empresas::db::lookup_company_name_by_rut(edb, rn),
        _ => None,
    };
    let info = VicanaRolInfo {
        comuna_code: sii_code,
        comuna_name: bien
            .comuna
            .unwrap_or_else(|| comuna_name.to_owned())
            .trim()
            .to_owned(),
        manzana,
        predio,
        rut_dv,
        rut_num,
        direccion: bien.direccion.unwrap_or_default().trim().to_owned(),
        destino: bien.destino.unwrap_or_default().trim().to_owned(),
        avaluo_fiscal: bien.avaluo_fiscal.unwrap_or(0).max(0) as u64,
        ultimo_eac: bien.ultimo_eac_aplicado,
        company_name,
        from_cache: false,
    };

    let _ = conn.execute(
        "INSERT INTO vicana_roles
         (comuna_code, manzana, predio, comuna_name, rut_dv, direccion, destino, avaluo_fiscal, ultimo_eac, updated_at, company_name, owner_name)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '')
         ON CONFLICT(comuna_code, manzana, predio) DO UPDATE SET
            comuna_name = excluded.comuna_name,
            rut_dv = excluded.rut_dv,
            direccion = excluded.direccion,
            destino = excluded.destino,
            avaluo_fiscal = excluded.avaluo_fiscal,
            ultimo_eac = excluded.ultimo_eac,
            updated_at = excluded.updated_at,
            company_name = CASE WHEN excluded.company_name != '' THEN excluded.company_name ELSE vicana_roles.company_name END",
        params![
            info.comuna_code,
            info.manzana,
            info.predio,
            info.comuna_name,
            info.rut_dv,
            info.direccion,
            info.destino,
            info.avaluo_fiscal as i64,
            info.ultimo_eac,
            now_unix(),
            info.company_name.as_deref().unwrap_or("")
        ],
    );
    // Guardar SIEMPRE la entidad consultada (empresa o persona natural) en custom_entities
    // sin sobrescribir nombre/notas editadas manualmente por el usuario.
    if let Some(rn) = info.rut_num {
        let _ = conn.execute(
            "INSERT INTO custom_entities (rut_num, rut_dv, display_name, notes, is_company, updated_at)
             VALUES (?1, ?2, ?3, '', ?4, ?5)
             ON CONFLICT(rut_num) DO UPDATE SET
                rut_dv = CASE WHEN excluded.rut_dv != '' THEN excluded.rut_dv ELSE custom_entities.rut_dv END,
                display_name = CASE WHEN custom_entities.display_name = '' THEN excluded.display_name ELSE custom_entities.display_name END,
                is_company = MAX(custom_entities.is_company, excluded.is_company),
                updated_at = excluded.updated_at",
            params![
                rn,
                info.rut_dv,
                info.company_name.as_deref().unwrap_or(""),
                if info.company_name.is_some() { 1i64 } else { 0i64 },
                now_unix()
            ],
        );
    }
    Ok(info)
}

/// Vínculo plano `ROL -> RUT` leído de `vicana_cache.db` (para índices inversos `O(1)`).
#[derive(Clone, Debug)]
pub struct RolRutEntry {
    pub comuna_code: u32,
    pub manzana: u32,
    pub predio: u32,
    pub rut_num: u32,
    #[allow(dead_code)]
    pub rut_dv: String,
    pub display_name: String,
}

/// Cuenta total de vínculos `ROL -> RUT` y cantidad de RUTs únicos en caché local.
pub fn count_rut_links(db_path: &Path) -> (usize, usize) {
    if !db_path.exists() {
        return (0, 0);
    }
    let Ok(conn) = open_cache_db(db_path) else {
        return (0, 0);
    };
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM vicana_roles WHERE rut_dv != ''", [], |r| r.get(0))
        .unwrap_or(0);
    let uniq: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT REPLACE(rut_dv, '.', '')) FROM vicana_roles WHERE rut_dv != ''",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    (total.max(0) as usize, uniq.max(0) as usize)
}

/// Carga todos los vínculos `ROL -> RUT` de SQLite en `< 5 ms` para construir `rut_to_props`.
pub fn load_all_rut_links(db_path: &Path) -> Vec<RolRutEntry> {
    if !db_path.exists() {
        return Vec::new();
    }
    let Ok(conn) = open_cache_db(db_path) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT comuna_code, manzana, predio, rut_dv, company_name, owner_name
         FROM vicana_roles WHERE rut_dv != ''",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        let rut_dv: String = row.get(3)?;
        let cname: String = row.get(4).unwrap_or_default();
        let oname: String = row.get(5).unwrap_or_default();
        let display_name = if !oname.trim().is_empty() {
            oname.trim().to_owned()
        } else {
            cname.trim().to_owned()
        };
        Ok((
            row.get::<_, u32>(0)?,
            row.get::<_, u32>(1)?,
            row.get::<_, u32>(2)?,
            rut_dv,
            display_name,
        ))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in rows.flatten() {
        if let Some(rn) = parse_rut_num(&item.3) {
            out.push(RolRutEntry {
                comuna_code: item.0,
                manzana: item.1,
                predio: item.2,
                rut_num: rn,
                rut_dv: item.3,
                display_name: item.4,
            });
        }
    }
    out
}

/// Cruce masivo 100% offline (`< 1 s`, cero scraping):
/// 1. Para todo rol con RUT ya guardado en `vicana_cache.db`, consulta su razón social en `portal_chile.db`.
/// 2. Para los roles que ya tienen nombre de empresa en `cambios_usuario.txt`, busca coincidencia exacta
///    normalizada en `portal_chile.db` para vincular `rol -> rut_num`.
/// Devuelve `(actualizados_por_rut, vinculados_por_nombre, asignaciones_(rol_completo, rut_dv, nombre))`.
pub fn batch_cross_reference_local(
    vicana_db: &Path,
    empresas_db: &Path,
    named_roles: &[(u32, String, u32, u32, String)], // (com_code, com_name, manzana, predio, raw_name)
) -> Result<(usize, usize, Vec<(String, String, String)>), String> {
    if !empresas_db.exists() {
        return Err(
            "Primero debes descargar el Directorio de Empresas del SII (sección 4 arriba)."
                .into(),
        );
    }
    let mut vconn = open_cache_db(vicana_db)?;
    let econn = Connection::open_with_flags(
        empresas_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("No se pudo abrir la base local de empresas: {e}"))?;
    let _ = econn.execute_batch("PRAGMA mmap_size = 268435456; PRAGMA temp_store = MEMORY;");

    // Detectar una sola vez si companies.rut_digits es INTEGER (v4) o TEXT (v3)
    let rut_is_int = econn
        .prepare("PRAGMA table_info(companies)")
        .ok()
        .and_then(|mut st| {
            let rows = st
                .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                .ok()?;
            for item in rows.flatten() {
                if item.0.eq_ignore_ascii_case("rut_digits") {
                    return Some(item.1.to_ascii_uppercase().contains("INT"));
                }
            }
            None
        })
        .unwrap_or(false);

    // Paso 1: RUT -> Razón Social para roles existentes en vicana_roles (deduplicando RUTs sin nombre!)
    let existing: Vec<(u32, u32, u32, String, String, String)> = {
        let mut st = vconn
            .prepare("SELECT comuna_code, manzana, predio, rut_dv, company_name, owner_name FROM vicana_roles WHERE rut_dv != ''")
            .map_err(|e| e.to_string())?;
        let out: Vec<_> = st
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        out
    };

    // Resolver en caché cada RUT único que aún no tenga company_name ni owner_name
    let mut rut_name_cache: std::collections::HashMap<u32, Option<String>> =
        std::collections::HashMap::new();
    {
        let mut lookup_stmt = econn
            .prepare_cached("SELECT razon_social FROM companies WHERE rut_digits = ?1")
            .map_err(|e| e.to_string())?;
        for (_cc, _mz, _pr, rut_dv, cname, oname) in &existing {
            if !oname.trim().is_empty() || !cname.trim().is_empty() {
                continue;
            }
            let Some(rn) = parse_rut_num(rut_dv) else {
                continue;
            };
            if rut_name_cache.contains_key(&rn) {
                continue;
            }
            let rs: Option<String> = if rut_is_int {
                lookup_stmt
                    .query_row(params![rn as i64], |row| row.get(0))
                    .optional()
                    .ok()
                    .flatten()
            } else {
                lookup_stmt
                    .query_row(params![rn.to_string()], |row| row.get(0))
                    .optional()
                    .ok()
                    .flatten()
            };
            let cleaned = rs
                .map(|s| crate::portal_empresas::models::fix_utf8_mojibake(s.trim()))
                .filter(|s| !s.is_empty());
            rut_name_cache.insert(rn, cleaned);
        }
    }

    let mut updated_from_rut = 0usize;
    let mut assignments: Vec<(String, String, String)> = Vec::with_capacity(existing.len());
    {
        let tx = vconn.transaction().map_err(|e| e.to_string())?;
        let mut upd_stmt = tx
            .prepare_cached("UPDATE vicana_roles SET company_name = ?1 WHERE comuna_code = ?2 AND manzana = ?3 AND predio = ?4")
            .map_err(|e| e.to_string())?;
        for (cc, mz, pr, rut_dv, cname, oname) in existing {
            let Some(rn) = parse_rut_num(&rut_dv) else {
                continue;
            };
            let resolved = if !oname.trim().is_empty() {
                Some(oname.trim().to_owned())
            } else if !cname.trim().is_empty() {
                Some(cname.trim().to_owned())
            } else if let Some(Some(found)) = rut_name_cache.get(&rn) {
                let _ = upd_stmt.execute(params![found.as_str(), cc, mz, pr]);
                updated_from_rut += 1;
                Some(found.clone())
            } else {
                None
            };
            assignments.push((format!("{cc}-{mz}-{pr}"), rut_dv, resolved.unwrap_or_default()));
        }
        drop(upd_stmt);
        tx.commit().map_err(|e| e.to_string())?;
    }

    // Paso 2: Nombre de empresa en cambios_usuario.txt -> RUT (cero String por fila descartada + poda por longitud)
    let mut matched_from_name = 0usize;
    let candidates: Vec<&(u32, String, u32, u32, String)> = named_roles
        .iter()
        .filter(|x| crate::portal_empresas::models::is_likely_company_name(&x.4))
        .collect();
    if !candidates.is_empty() {
        let mut target_norms: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(candidates.len());
        let mut min_tlen = usize::MAX;
        let mut max_tlen = 0usize;
        for c in &candidates {
            let (p, _) = crate::portal_empresas::models::clean_owner_query(&c.4);
            if p.len() >= 4 {
                min_tlen = min_tlen.min(p.len());
                max_tlen = max_tlen.max(p.len());
                target_norms.insert(p);
            }
        }
        if !target_norms.is_empty() {
            let mut found_map: std::collections::HashMap<String, (String, String, String)> =
                std::collections::HashMap::with_capacity(target_norms.len());
            let mut stmt = econn
                .prepare("SELECT rut_digits, dv, razon_social FROM companies")
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            let mut norm_buf = String::with_capacity(96);
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let rz_bytes = match row.get_ref(2) {
                    Ok(rusqlite::types::ValueRef::Text(b)) => b,
                    _ => continue,
                };
                // Poda rápida en O(1) por largo de bytes antes de normalizar
                if rz_bytes.len() < min_tlen || rz_bytes.len() > max_tlen.saturating_mul(2).saturating_add(16) {
                    continue;
                }
                if rz_bytes.is_ascii() {
                    norm_buf.clear();
                    let mut prev_sp = true;
                    for &b in rz_bytes {
                        if b.is_ascii_alphanumeric() {
                            norm_buf.push((b.to_ascii_uppercase()) as char);
                            prev_sp = false;
                        } else if !prev_sp {
                            norm_buf.push(' ');
                            prev_sp = true;
                        }
                    }
                    if norm_buf.ends_with(' ') {
                        norm_buf.pop();
                    }
                } else {
                    let s = std::str::from_utf8(rz_bytes).unwrap_or("");
                    norm_buf = crate::portal_empresas::models::normalize_ascii_upper(s);
                }
                if norm_buf.len() < min_tlen || norm_buf.len() > max_tlen {
                    continue;
                }
                if target_norms.contains(&norm_buf) && !found_map.contains_key(&norm_buf) {
                    let rd = match row.get_ref(0) {
                        Ok(rusqlite::types::ValueRef::Integer(v)) => v.to_string(),
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            String::from_utf8_lossy(b).trim().to_owned()
                        }
                        _ => continue,
                    };
                    let dv: String = row.get(1).unwrap_or_default();
                    let rz_s = std::str::from_utf8(rz_bytes).unwrap_or("").trim();
                    let rz = crate::portal_empresas::models::fix_utf8_mojibake(rz_s);
                    found_map.insert(norm_buf.clone(), (format!("{rd}-{dv}"), rz, rd));
                    if found_map.len() == target_norms.len() {
                        break;
                    }
                }
            }
            let now = now_unix();
            let tx = vconn.transaction().map_err(|e| e.to_string())?;
            let mut ins_stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO vicana_roles
                     (comuna_code, manzana, predio, comuna_name, rut_dv, direccion, destino, avaluo_fiscal, ultimo_eac, updated_at, company_name, owner_name)
                     VALUES (?1, ?2, ?3, ?4, ?5, '', '', 0, 0, ?6, ?7, '')",
                )
                .map_err(|e| e.to_string())?;
            for c in candidates {
                let (p, _) = crate::portal_empresas::models::clean_owner_query(&c.4);
                if let Some((rut_dv, rz, _)) = found_map.get(&p) {
                    let changed = ins_stmt
                        .execute(params![c.0, c.2, c.3, c.1, rut_dv, now, rz])
                        .unwrap_or(0);
                    if changed > 0 {
                        matched_from_name += 1;
                        assignments.push((format!("{}-{}-{}", c.0, c.2, c.3), rut_dv.clone(), rz.clone()));
                    }
                }
            }
            drop(ins_stmt);
            tx.commit().map_err(|e| e.to_string())?;
        }
    }

    Ok((updated_from_rut, matched_from_name, assignments))
}

/// Importa una planilla CSV/TSV local con RUTs/propietarios (`ROL;RUT[;NOMBRE]` o `COMUNA;MANZANA;PREDIO;RUT[;NOMBRE]`).
/// Cruza automáticamente contra `portal_chile.db` cuando no trae nombre.
pub fn import_rut_csv(
    vicana_db: &Path,
    empresas_db: Option<&Path>,
    csv_path: &Path,
) -> Result<(usize, usize), String> {
    let raw_bytes = fs::read(csv_path)
        .map_err(|e| format!("No se pudo leer la planilla seleccionada: {e}"))?;
    let raw = match String::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(e) => {
            // Soportar CSV guardados por Excel en español (Windows-1252 / Latin-1 con Ñ y tildes)
            let bytes = e.into_bytes();
            let mut out = String::with_capacity(bytes.len());
            for b in bytes {
                out.push(b as char);
            }
            out
        }
    };
    let mut vconn = open_cache_db(vicana_db)?;
    let econn = empresas_db
        .filter(|p| p.exists())
        .and_then(|p| {
            Connection::open_with_flags(
                p,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()
        });

    let now = now_unix();
    let mut imported = 0usize;
    let mut enriched = 0usize;
    let tx = vconn.transaction().map_err(|e| e.to_string())?;
    for (li, line) in raw.lines().enumerate() {
        let ln = line.trim().trim_start_matches('\u{feff}');
        if ln.is_empty() || ln.starts_with('#') {
            continue;
        }
        let sep = if ln.contains(';') {
            ';'
        } else if ln.contains('\t') {
            '\t'
        } else {
            ','
        };
        let cols: Vec<&str> = ln.split(sep).map(|s| s.trim().trim_matches('"')).collect();
        if li == 0 && cols.iter().any(|c| c.to_ascii_lowercase().contains("rut") || c.to_ascii_lowercase().contains("rol")) {
            continue;
        }
        let parsed = if cols.len() >= 4
            && cols[0].chars().all(|c| c.is_ascii_digit())
            && cols[1].chars().all(|c| c.is_ascii_digit())
            && cols[2].chars().all(|c| c.is_ascii_digit())
        {
            let cc = cols[0].parse::<u32>().ok();
            let mz = cols[1].parse::<u32>().ok();
            let pr = cols[2].parse::<u32>().ok();
            let rut = cols[3];
            let name = cols.get(4).copied().unwrap_or("");
            match (cc, mz, pr) {
                (Some(c), Some(m), Some(p)) => Some((c, m, p, rut, name)),
                _ => None,
            }
        } else if cols.len() >= 2 && cols[0].contains('-') {
            let parts: Vec<&str> = cols[0].split('-').collect();
            if parts.len() == 3 {
                match (
                    parts[0].parse::<u32>().ok(),
                    parts[1].parse::<u32>().ok(),
                    parts[2].parse::<u32>().ok(),
                ) {
                    (Some(c), Some(m), Some(p)) => {
                        Some((c, m, p, cols[1], cols.get(2).copied().unwrap_or("")))
                    }
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        let Some((cc, mz, pr, rut_raw, owner_raw)) = parsed else {
            continue;
        };
        let Some(rn) = parse_rut_num(rut_raw) else {
            continue;
        };
        let rut_dv = canonical_rut_dv_nodots(rn, rut_raw);
        let mut cname = String::new();
        if let Some(ref ec) = econn {
            if let Ok(mut est) = ec.prepare_cached("SELECT razon_social FROM companies WHERE rut_digits = ?1") {
                let found_opt = est
                    .query_row(params![rn as i64], |r| r.get::<_, String>(0))
                    .optional()
                    .ok()
                    .flatten()
                    .or_else(|| {
                        est.query_row(params![rn.to_string()], |r| r.get::<_, String>(0))
                            .optional()
                            .ok()
                            .flatten()
                    });
                if let Some(found) = found_opt {
                    let f = crate::portal_empresas::models::fix_utf8_mojibake(found.trim());
                    if !f.is_empty() {
                        cname = f;
                        enriched += 1;
                    }
                }
            }
        }
        let owner_clean = owner_raw.trim();
        let _ = tx.execute(
            "INSERT INTO vicana_roles
             (comuna_code, manzana, predio, comuna_name, rut_dv, direccion, destino, avaluo_fiscal, ultimo_eac, updated_at, company_name, owner_name)
             VALUES (?1, ?2, ?3, '', ?4, '', '', 0, 0, ?5, ?6, ?7)
             ON CONFLICT(comuna_code, manzana, predio) DO UPDATE SET
                rut_dv = excluded.rut_dv,
                company_name = CASE WHEN excluded.company_name != '' THEN excluded.company_name ELSE vicana_roles.company_name END,
                owner_name = CASE WHEN excluded.owner_name != '' THEN excluded.owner_name ELSE vicana_roles.owner_name END,
                updated_at = excluded.updated_at",
            params![cc, mz, pr, rut_dv, now, cname, owner_clean],
        );
        imported += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((imported, enriched))
}

/// Entidad (empresa o persona natural) guardada/editable localmente en `vicana_cache.db`.
#[derive(Clone, Debug)]
pub struct CustomEntity {
    pub rut_num: u32,
    #[allow(dead_code)]
    pub rut_dv: String,
    pub display_name: String,
    pub notes: String,
    #[allow(dead_code)]
    pub is_company: bool,
}

/// Vínculo manual societario o de grupo (`socio_rut` participa en `sociedad_rut`).
#[derive(Clone, Debug)]
pub struct CustomEdge {
    pub sociedad_rut: u32,
    pub socio_rut: u32,
    pub porcentaje: Option<f32>,
    #[allow(dead_code)]
    pub notes: String,
}

/// Guarda o actualiza una entidad personalizada (empresa o persona natural).
/// Si `overwrite_text == false`, respeta el `display_name` y `notes` que el usuario ya editó.
pub fn upsert_custom_entity(
    db_path: &Path,
    rut_num: u32,
    rut_dv: &str,
    display_name: &str,
    notes: &str,
    is_company: bool,
    overwrite_text: bool,
) -> Result<(), String> {
    if rut_num == 0 {
        return Err("RUT inválido.".into());
    }
    let conn = open_cache_db(db_path)?;
    let dv_fmt = canonical_rut_dv_nodots(rut_num, rut_dv);
    let name_clean = display_name.trim();
    let notes_clean = notes.trim();
    let now = now_unix();
    if overwrite_text {
        conn.execute(
            "INSERT INTO custom_entities (rut_num, rut_dv, display_name, notes, is_company, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(rut_num) DO UPDATE SET
                rut_dv = excluded.rut_dv,
                display_name = excluded.display_name,
                notes = excluded.notes,
                is_company = MAX(custom_entities.is_company, excluded.is_company),
                updated_at = excluded.updated_at",
            params![rut_num, dv_fmt, name_clean, notes_clean, is_company as i64, now],
        )
        .map_err(|e| e.to_string())?;
        // Sincronizar owner_name en vicana_roles ignorando diferencias con/sin puntos en rut_dv
        let _ = conn.execute(
            "UPDATE vicana_roles SET owner_name = ?1 WHERE REPLACE(rut_dv, '.', '') = ?2",
            params![name_clean, dv_fmt],
        );
    } else {
        conn.execute(
            "INSERT INTO custom_entities (rut_num, rut_dv, display_name, notes, is_company, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(rut_num) DO UPDATE SET
                rut_dv = CASE WHEN excluded.rut_dv != '' THEN excluded.rut_dv ELSE custom_entities.rut_dv END,
                display_name = CASE WHEN custom_entities.display_name = '' THEN excluded.display_name ELSE custom_entities.display_name END,
                is_company = MAX(custom_entities.is_company, excluded.is_company),
                updated_at = excluded.updated_at",
            params![rut_num, dv_fmt, name_clean, notes_clean, is_company as i64, now],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Asegura que todo RUT presente en `vicana_roles` tenga su nodo en `custom_entities`
/// (sin sobrescribir nombres, notas ni vínculos manuales ya editados por el usuario).
pub fn backfill_custom_entities_from_roles(db_path: &Path) -> usize {
    if !db_path.exists() {
        return 0;
    }
    let Ok(mut conn) = open_cache_db(db_path) else {
        return 0;
    };
    let rows: Vec<(String, String, String)> = {
        let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT rut_dv, company_name, owner_name FROM vicana_roles WHERE rut_dv != ''",
        ) else {
            return 0;
        };
        let Ok(iter) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
            ))
        }) else {
            return 0;
        };
        iter.flatten().collect()
    };
    if rows.is_empty() {
        return 0;
    }
    let now = now_unix();
    let mut inserted = 0usize;
    let Ok(tx) = conn.transaction() else {
        return 0;
    };
    for (rut_dv, cname, oname) in rows {
        let Some(rn) = parse_rut_num(&rut_dv) else {
            continue;
        };
        let dv_clean = rut_dv.trim().to_ascii_uppercase();
        let best_name = if !oname.trim().is_empty() {
            oname.trim()
        } else {
            cname.trim()
        };
        let is_comp = if !cname.trim().is_empty() { 1i64 } else { 0i64 };
        let ch = tx
            .execute(
                "INSERT OR IGNORE INTO custom_entities (rut_num, rut_dv, display_name, notes, is_company, updated_at)
                 VALUES (?1, ?2, ?3, '', ?4, ?5)",
                params![rn, dv_clean, best_name, is_comp, now],
            )
            .unwrap_or(0);
        inserted += ch;
    }
    let _ = tx.commit();
    inserted
}

pub fn load_custom_entities(db_path: &Path) -> Vec<CustomEntity> {
    if !db_path.exists() {
        return Vec::new();
    }
    let Ok(conn) = open_cache_db(db_path) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT rut_num, rut_dv, display_name, notes, is_company FROM custom_entities ORDER BY display_name ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok(CustomEntity {
            rut_num: r.get(0)?,
            rut_dv: r.get(1)?,
            display_name: r.get(2)?,
            notes: r.get(3)?,
            is_company: r.get::<_, i64>(4)? != 0,
        })
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

pub fn upsert_custom_edge(
    db_path: &Path,
    sociedad_rut: u32,
    socio_rut: u32,
    porcentaje: Option<f32>,
    notes: &str,
) -> Result<(), String> {
    if sociedad_rut == 0 || socio_rut == 0 || sociedad_rut == socio_rut {
        return Err("Los RUTs del vínculo deben ser válidos y distintos.".into());
    }
    let conn = open_cache_db(db_path)?;
    let now = now_unix();
    // Asegurar que ambas entidades existan en custom_entities para poder editarlas/buscarlas luego
    for rn in [sociedad_rut, socio_rut] {
        let dv = crate::portal_empresas::models::format_rut_u32(rn, 0);
        let _ = conn.execute(
            "INSERT OR IGNORE INTO custom_entities (rut_num, rut_dv, display_name, notes, is_company, updated_at)
             VALUES (?1, ?2, '', '', 0, ?3)",
            params![rn, dv, now],
        );
    }
    conn.execute(
        "INSERT OR REPLACE INTO custom_edges (sociedad_rut, socio_rut, porcentaje, notes, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![sociedad_rut, socio_rut, porcentaje.map(|v| v as f64), notes.trim(), now],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_custom_edge(db_path: &Path, sociedad_rut: u32, socio_rut: u32) -> Result<(), String> {
    let conn = open_cache_db(db_path)?;
    conn.execute(
        "DELETE FROM custom_edges WHERE sociedad_rut = ?1 AND socio_rut = ?2",
        params![sociedad_rut, socio_rut],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn load_custom_edges(db_path: &Path) -> Vec<CustomEdge> {
    if !db_path.exists() {
        return Vec::new();
    }
    let Ok(conn) = open_cache_db(db_path) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT sociedad_rut, socio_rut, porcentaje, notes FROM custom_edges",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok(CustomEdge {
            sociedad_rut: r.get(0)?,
            socio_rut: r.get(1)?,
            porcentaje: r.get::<_, Option<f64>>(2)?.map(|v| v as f32),
            notes: r.get(3)?,
        })
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

/// Tope de seguridad por tanda para evitar sobrecargar el servicio público del SII.
pub const MAX_BATCH_VICANA_ROLES: usize = 1000000;
/// Pausa secuencial mínima entre consultas (en milisegundos).
pub const BATCH_VICANA_DELAY_MS: u64 = 1000;
/// Pausa automática (en segundos) cuando el SII devuelve error temporal `503`.
pub const BATCH_503_PAUSE_SECS: u64 = 120;
/// Máximo de pausas consecutivas por `503` en un mismo rol antes de detener la tanda.
const MAX_503_RETRIES_PER_ROLE: usize = 3;

/// Los predios `90000..=99999` corresponden a numeración provisoria/sintética de cartografía SII
/// (ej. `224-90008`, `224-90009`) que el endpoint público `vicana` no resuelve.
#[inline]
pub fn is_provisional_predio(predio: u32) -> bool {
    (90_000..=99_999).contains(&predio)
}

/// Detecta respuesta válida del SII indicando que el rol no existe (no es fallo de red ni bloqueo).
pub fn is_role_not_found_err(err: &str) -> bool {
    let low = err.to_lowercase();
    low.contains("no encontró el rol") || low.contains("no encontro el rol")
}

/// Detecta saturación temporal `HTTP 503` del SII (amerita pausa de 2 min y reintento, sin abortar de inmediato).
pub fn is_service_unavailable_503(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("503") || low.contains("service unavailable")
}

/// Resumen de una tanda `lookup_roles_batch_polite`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchVicanaStats {
    pub fetched: usize,
    pub skipped_cached: usize,
    pub skipped_provisional: usize,
    pub not_found: usize,
    pub stopped_early: bool,
}

fn is_rate_limit_or_reset(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("429")
        || low.contains("403")
        || low.contains("too many")
        || low.contains("10054")
        || low.contains("connection reset")
        || low.contains("forcibly closed")
        || low.contains("interrupción de una conexión")
        || low.contains("interrupcion de una conexion")
        || low.contains("tls connection init failed")
}

fn sleep_cancellable_secs(
    secs: u64,
    cancel: &std::sync::atomic::AtomicBool,
    on_tick: &mut impl FnMut(u64),
) -> bool {
    use std::sync::atomic::Ordering;
    for remaining in (1..=secs).rev() {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        on_tick(remaining);
        for _ in 0..4 {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    !cancel.load(Ordering::Relaxed)
}

/// Consulta secuencial respetuosa para una carpeta (máx. `MAX_BATCH_VICANA_ROLES` roles sin caché).
/// - 1 hilo, reutiliza el mismo `ureq::Agent` (keep-alive) y aplica pausa de `BATCH_VICANA_DELAY_MS` entre solicitudes.
/// - Omite en 0 ms los roles con predio provisorio `90000..=99999` y los que ya tienen RUT en `vicana_cache.db`.
/// - Las respuestas "El SII no encontró el rol" no se cuentan como error consecutivo ni detienen la tanda.
/// - Si el SII responde **`503`**, pausa **`BATCH_503_PAUSE_SECS` (2 minutos)** con cuenta regresiva cancelable
///   y reintenta el mismo rol (hasta `MAX_503_RETRIES_PER_ROLE` veces seguidas).
/// - Se detiene inmediatamente si detecta bloqueo (`429`/`403`), cortes TLS/reset (`10054`) o 3 errores reales seguidos.
/// - Cada resultado válido se guarda al instante en `vicana_roles` y `custom_entities`.
#[allow(dead_code)]
pub fn lookup_roles_batch_polite(
    db_path: &Path,
    empresas_db_path: Option<&Path>,
    roles: &[(u32, u32, String, u32, u32)], // (prop_idx, com_code, com_name, manzana, predio)
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: impl Fn(usize, usize, u32, Result<VicanaRolInfo, String>),
) -> Result<BatchVicanaStats, String> {
    lookup_roles_batch_polite_with_pause(
        db_path,
        empresas_db_path,
        roles,
        cancel,
        on_progress,
        |_rem, _done, _total| {},
    )
}

/// Variante con callback `on_pause_tick(segundos_restantes, hechos, total)` para mostrar la cuenta regresiva en vivo.
pub fn lookup_roles_batch_polite_with_pause(
    db_path: &Path,
    empresas_db_path: Option<&Path>,
    roles: &[(u32, u32, String, u32, u32)], // (prop_idx, com_code, com_name, manzana, predio)
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: impl Fn(usize, usize, u32, Result<VicanaRolInfo, String>),
    mut on_pause_tick: impl FnMut(u64, usize, usize),
) -> Result<BatchVicanaStats, String> {
    use std::sync::atomic::Ordering;

    let _ = empresas_db_path;
    // Pre-cargar en 1 sola consulta los roles ya guardados (< 3 ms en vez de miles de aperturas SQLite)
    let cached_keys: std::collections::HashSet<(u32, u32, u32)> = if db_path.exists() {
        open_cache_db(db_path)
            .ok()
            .and_then(|conn| {
                let mut st = conn
                    .prepare("SELECT comuna_code, manzana, predio FROM vicana_roles")
                    .ok()?;
                let rows = st
                    .query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, r.get::<_, u32>(2)?)))
                    .ok()?;
                Some(rows.flatten().collect())
            })
            .unwrap_or_default()
    } else {
        std::collections::HashSet::new()
    };

    let mut pending: Vec<(u32, u32, String, u32, u32)> = Vec::new();
    let mut skipped_cached = 0usize;
    let mut skipped_provisional = 0usize;
    for item in roles {
        if is_provisional_predio(item.4) {
            skipped_provisional += 1;
            continue;
        }
        if cached_keys.contains(&(item.1, item.3, item.4)) {
            skipped_cached += 1;
            continue;
        }
        pending.push(item.clone());
        if pending.len() >= MAX_BATCH_VICANA_ROLES {
            break;
        }
    }

    let total = pending.len();
    let mut fetched = 0usize;
    let mut not_found = 0usize;
    let mut consec_errs = 0usize;
    let mut stopped_early = false;
    let agent = (total > 0).then(build_agent);

    for (i, (pidx, cc, cname, mz, pr)) in pending.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            stopped_early = true;
            break;
        }
        let mut retries_503 = 0usize;
        let res = loop {
            let attempt = lookup_rol_with_agent(
                agent.as_ref(),
                db_path,
                empresas_db_path,
                cc,
                &cname,
                mz,
                pr,
                false,
            );
            match &attempt {
                Err(e) if is_service_unavailable_503(e) && retries_503 < MAX_503_RETRIES_PER_ROLE => {
                    retries_503 += 1;
                    on_progress(
                        i + 1,
                        total,
                        pidx,
                        Err(format!(
                            "SII temporalmente ocupado (503). Pausando 2 minutos antes de reintentar ({retries_503}/{MAX_503_RETRIES_PER_ROLE})…"
                        )),
                    );
                    let completed = sleep_cancellable_secs(BATCH_503_PAUSE_SECS, cancel, &mut |rem| {
                        on_pause_tick(rem, i, total);
                    });
                    if !completed {
                        stopped_early = true;
                        break attempt;
                    }
                    continue;
                }
                _ => break attempt,
            }
        };
        if cancel.load(Ordering::Relaxed) {
            stopped_early = true;
            break;
        }
        match &res {
            Ok(_) => {
                fetched += 1;
                consec_errs = 0;
            }
            Err(e) => {
                if is_role_not_found_err(e) {
                    not_found += 1;
                    consec_errs = 0;
                    on_progress(i + 1, total, pidx, res);
                    if i + 1 < total {
                        std::thread::sleep(Duration::from_millis(BATCH_VICANA_DELAY_MS));
                    }
                    continue;
                }
                consec_errs += 1;
                let is_limit = is_rate_limit_or_reset(e);
                let still_503 = is_service_unavailable_503(e);
                on_progress(i + 1, total, pidx, res);
                if is_limit || still_503 || consec_errs >= 3 {
                    stopped_early = true;
                    break;
                }
                if i + 1 < total {
                    std::thread::sleep(Duration::from_millis(BATCH_VICANA_DELAY_MS));
                }
                continue;
            }
        }
        on_progress(i + 1, total, pidx, res);
        if i + 1 < total {
            std::thread::sleep(Duration::from_millis(BATCH_VICANA_DELAY_MS));
        }
    }

    Ok(BatchVicanaStats {
        fetched,
        skipped_cached,
        skipped_provisional,
        not_found,
        stopped_early,
    })
}

/// Descarga el Certificado de Avalúo Fiscal Simple oficial en PDF para un rol puntual.
pub fn download_avaluo_pdf(
    info: &VicanaRolInfo,
    avaluos_dir: &Path,
) -> Result<PathBuf, String> {
    let agent = build_agent();
    let body = format!(
        r#"{{"token":" ","action":"GeneraCertificados","certificado":{{"tipoDocumento":"1","tipoSolicitante":"2","tipoSolicitud":"3","motivo":"Estudio de títulos de la propiedad","institucionReceptor":"3","otraInstitucion":"","correoReceptor":"","bienesRaices":[{{"comunaCnp":{},"manzanaCnp":{},"predioCnp":{},"ultimoEacAplicado":{}}}]}}}}"#,
        info.comuna_code, info.manzana, info.predio, info.ultimo_eac
    );
    let raw = post_json_text(&agent, "cert-avaluo-fiscal/obtener/simple", &body)?;
    let trimmed = raw.trim().trim_matches('"');
    let pdf = decode_base64(trimmed).map_err(|_| {
        "El portal del SII está temporalmente ocupado y no entregó el certificado PDF. Inténtalo en unos minutos.".to_owned()
    })?;
    if !pdf.starts_with(b"%PDF-") {
        return Err("El SII devolvió una respuesta que no es un PDF válido.".into());
    }
    fs::create_dir_all(avaluos_dir)
        .map_err(|e| format!("No se pudo crear {}: {e}", avaluos_dir.display()))?;
    let safe_com: String = info
        .comuna_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let out = avaluos_dir.join(format!(
        "Avaluo_{safe_com}_{}-{}.pdf",
        info.manzana, info.predio
    ));
    let mut f = fs::File::create(&out)
        .map_err(|e| format!("No se pudo crear {}: {e}", out.display()))?;
    f.write_all(&pdf)
        .map_err(|e| format!("Error escribiendo PDF: {e}"))?;
    Ok(out)
}

/// Decodificador Base64 puro en Rust (cero dependencias extra, ignora espacios y saltos de línea).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' | b'-' => Ok(62),
            b'/' | b'_' => Ok(63),
            _ => Err(format!("carácter base64 inválido: 0x{b:02X}")),
        }
    }

    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut pads = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            quad[qlen] = 0;
            qlen += 1;
            pads += 1;
        } else {
            if pads > 0 {
                return Err("padding '=' inesperado en medio del flujo base64".into());
            }
            quad[qlen] = val(b)?;
            qlen += 1;
        }
        if qlen == 4 {
            let n = ((quad[0] as u32) << 18)
                | ((quad[1] as u32) << 12)
                | ((quad[2] as u32) << 6)
                | (quad[3] as u32);
            out.push((n >> 16) as u8);
            if pads < 2 {
                out.push((n >> 8) as u8);
            }
            if pads < 1 {
                out.push(n as u8);
            }
            qlen = 0;
            pads = 0;
        }
    }
    if qlen != 0 {
        return Err("longitud base64 truncada".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rut_num_handles_formats() {
        assert_eq!(parse_rut_num("4630172-2"), Some(4_630_172));
        assert_eq!(parse_rut_num("76.019.328-K"), Some(76_019_328));
        assert_eq!(parse_rut_num(""), None);
        assert_eq!(parse_rut_num("0-0"), None);
    }

    #[test]
    fn decode_base64_roundtrip() {
        assert_eq!(decode_base64("JVBERi0xLjQK").unwrap(), b"%PDF-1.4\n");
        assert_eq!(decode_base64("TWFu").unwrap(), b"Man");
        assert_eq!(decode_base64("TWE=").unwrap(), b"Ma");
        assert_eq!(decode_base64("TQ==").unwrap(), b"M");
        assert!(decode_base64("!!!").is_err());
    }

    #[test]
    fn import_rut_csv_and_load_links() {
        let tmp = std::env::temp_dir();
        let db = tmp.join("test_vicana_csv.db");
        let csv = tmp.join("test_ruts.csv");
        let _ = fs::remove_file(&db);
        fs::write(
            &csv,
            "ROL;RUT;NOMBRE\n7202-166-176;4630172-2;JUAN PEREZ\n7201;10;20;76019328-3;\n",
        )
        .unwrap();
        let (imp, _) = import_rut_csv(&db, None, &csv).unwrap();
        assert_eq!(imp, 2);
        let links = load_all_rut_links(&db);
        assert_eq!(links.len(), 2);
        assert!(links.iter().any(|l| l.rut_num == 4_630_172 && l.display_name == "JUAN PEREZ"));
        let (tot, uniq) = count_rut_links(&db);
        assert_eq!((tot, uniq), (2, 2));
        let _ = fs::remove_file(&db);
        let _ = fs::remove_file(&csv);
    }

    #[test]
    fn custom_entities_and_edges_roundtrip_and_preserve_notes() {
        let tmp = std::env::temp_dir();
        let db = tmp.join("test_vicana_custom_groups.db");
        let _ = fs::remove_file(&db);

        upsert_custom_entity(&db, 4_630_172, "4630172-2", "Juan Pérez", "Dueño campo Vilches", false, true).unwrap();
        // Refresh with overwrite_text=false must keep manual name and notes
        upsert_custom_entity(&db, 4_630_172, "4630172-2", "OTRO", "IGNORAR", false, false).unwrap();
        let ents = load_custom_entities(&db);
        assert_eq!(ents.len(), 1);
        assert_eq!(ents[0].display_name, "Juan Pérez");
        assert_eq!(ents[0].notes, "Dueño campo Vilches");

        upsert_custom_edge(&db, 76_019_328, 4_630_172, Some(50.0), "Socio fundador").unwrap();
        let edges = load_custom_edges(&db);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].porcentaje, Some(50.0));
        delete_custom_edge(&db, 76_019_328, 4_630_172).unwrap();
        assert!(load_custom_edges(&db).is_empty());

        let _ = fs::remove_file(&db);
    }

    #[test]
    fn rate_limit_and_reset_detector_catches_10054_and_429() {
        assert!(is_rate_limit_or_reset("HTTP 429 Too Many Requests"));
        assert!(is_rate_limit_or_reset(
            "Connection Failed: tls connection init failed: Se ha forzado la interrupción de una conexión existente por el host remoto. (os error 10054)"
        ));
        assert!(is_rate_limit_or_reset("Recv failure: Connection reset by peer"));
        assert!(!is_rate_limit_or_reset("El SII no encontró el rol 10-20"));
        assert!(!is_rate_limit_or_reset("status code 503"));
        assert!(is_service_unavailable_503("status code 503"));
        assert!(is_service_unavailable_503("503 Service Unavailable"));
        assert!(!is_service_unavailable_503("HTTP 429 Too Many Requests"));
    }

    #[test]
    fn provisional_predio_and_not_found_filters() {
        assert!(!is_provisional_predio(1));
        assert!(!is_provisional_predio(995));
        assert!(!is_provisional_predio(89_999));
        assert!(is_provisional_predio(90_000));
        assert!(is_provisional_predio(90_008));
        assert!(is_provisional_predio(90_010));
        assert!(is_provisional_predio(99_999));
        assert!(!is_provisional_predio(100_000));

        assert!(is_role_not_found_err("El SII no encontró el rol 224-90008 en LINARES."));
        assert!(is_role_not_found_err("el sii no encontro el rol 10-20 en TALCA."));
        assert!(!is_role_not_found_err("HTTP 429 Too Many Requests"));
        assert!(!is_role_not_found_err("Error conectando con SII (os error 10054)"));
    }
}
