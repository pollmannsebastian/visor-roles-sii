//! On-demand SQLite detail lookup (`O(log N)` primary key) + in-memory LRU cache.

use crate::portal_empresas::models::{fix_utf8_mojibake, CompanyDetail, YearlyRecord};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub const DEFAULT_DB_PATH: &str = "data/portal_chile.db";

pub struct DetailDatabase {
    conn: Connection,
    #[allow(dead_code)]
    path: PathBuf,
    /// `true` si `company_history` aún tiene las 4 columnas de texto antiguas (compatibilidad v3)
    legacy_history_cols: bool,
    /// `true` si `companies.rut_digits` es `INTEGER PRIMARY KEY` (esquema compacto v4)
    integer_rut_key: bool,
}

fn detect_schema_flags(conn: &Connection) -> (bool, bool) {
    let mut legacy_hist = false;
    if let Ok(mut st) = conn.prepare("PRAGMA table_info(company_history)") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                if col.eq_ignore_ascii_case("rubro") {
                    legacy_hist = true;
                }
            }
        }
    }
    let mut int_rut = false;
    if let Ok(mut st) = conn.prepare("PRAGMA table_info(companies)") {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
            for (name, ty) in rows.flatten() {
                if name.eq_ignore_ascii_case("rut_digits") && ty.to_ascii_uppercase().contains("INT") {
                    int_rut = true;
                }
            }
        }
    }
    (legacy_hist, int_rut)
}

impl DetailDatabase {
    pub fn open_readonly<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        let conn = Connection::open_with_flags(
            &path_buf,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("No se pudo abrir la base de empresas: {}", e))?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));
        let _ = conn.execute_batch(
            "PRAGMA mmap_size = 134217728; PRAGMA cache_size = -16000; PRAGMA temp_store = MEMORY;",
        );
        let (legacy_history_cols, integer_rut_key) = detect_schema_flags(&conn);
        Ok(Self {
            conn,
            path: path_buf,
            legacy_history_cols,
            integer_rut_key,
        })
    }

    #[allow(dead_code)]
    pub fn open_rw<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        if let Some(parent) = path_buf.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("No se pudo crear la carpeta de datos: {}", e))?;
            }
        }
        let conn = Connection::open(&path_buf)
            .map_err(|e| format!("No se pudo abrir la base de empresas: {}", e))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -64000;
            PRAGMA mmap_size = 134217728;
            ",
        )
        .map_err(|e| format!("No se pudo configurar la base de empresas: {}", e))?;
        let mut db = Self {
            conn,
            path: path_buf,
            legacy_history_cols: false,
            integer_rut_key: true,
        };
        db.init_schema()?;
        let (lh, ir) = detect_schema_flags(&db.conn);
        db.legacy_history_cols = lh;
        db.integer_rut_key = ir;
        Ok(db)
    }

    #[allow(dead_code)]
    pub fn init_schema(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS companies (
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

                CREATE TABLE IF NOT EXISTS company_history (
                    rut_digits             INTEGER NOT NULL,
                    anio_comercial         INTEGER NOT NULL,
                    tramo_ventas           INTEGER NOT NULL DEFAULT 0,
                    n_trabajadores         INTEGER NOT NULL DEFAULT 0,
                    tramo_capital_positivo INTEGER,
                    tramo_capital_negativo INTEGER,
                    PRIMARY KEY (rut_digits, anio_comercial)
                );

                CREATE TABLE IF NOT EXISTS ownership (
                    rut_sociedad INTEGER NOT NULL,
                    rut_socio    INTEGER NOT NULL,
                    porcentaje   REAL
                );
                ",
            )
            .map_err(|e| format!("No se pudo preparar la estructura de empresas: {}", e))
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(dead_code)]
    pub fn raw_conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn get_company_detail(&self, rut_digits: &str) -> Result<Option<CompanyDetail>, String> {
        let rut_clean = rut_digits.trim();
        let rut_i64 = rut_clean.parse::<i64>().unwrap_or(-1);
        let map_company_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<CompanyDetail> {
            let rut_s = match row.get_ref(0)? {
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                _ => rut_clean.to_owned(),
            };
            Ok(CompanyDetail {
                rut_digits: rut_s,
                dv: row.get(1)?,
                razon_social: fix_utf8_mojibake(&row.get::<_, String>(2)?),
                ultimo_anio: row.get(3)?,
                tramo_ventas: row.get(4)?,
                n_trabajadores: row.get(5)?,
                tramo_capital_positivo: row.get(6)?,
                tramo_capital_negativo: row.get(7)?,
                rubro: fix_utf8_mojibake(&row.get::<_, String>(8)?),
                subrubro: fix_utf8_mojibake(&row.get::<_, String>(9)?),
                actividad_economica: fix_utf8_mojibake(&row.get::<_, String>(10)?),
                region: fix_utf8_mojibake(&row.get::<_, String>(11)?),
                provincia: fix_utf8_mojibake(&row.get::<_, String>(12)?),
                comuna: fix_utf8_mojibake(&row.get::<_, String>(13)?),
                tipo_contribuyente: fix_utf8_mojibake(&row.get::<_, String>(14)?),
                subtipo_contribuyente: fix_utf8_mojibake(&row.get::<_, String>(15)?),
                fecha_inicio_actividades: row.get(16)?,
                fecha_termino_giro: row.get(17)?,
                history: Vec::new(),
            })
        };

        let sql_c = "
            SELECT rut_digits, dv, razon_social, ultimo_anio, tramo_ventas, n_trabajadores,
                   tramo_capital_positivo, tramo_capital_negativo, rubro, subrubro,
                   actividad_economica, region, provincia, comuna, tipo_contribuyente,
                   subtipo_contribuyente, fecha_inicio_actividades, fecha_termino_giro
            FROM companies
            WHERE rut_digits = ?1
        ";
        let mut c_stmt = self
            .conn
            .prepare_cached(sql_c)
            .map_err(|e| format!("No se pudo consultar la ficha de la empresa: {}", e))?;

        let row_opt = if self.integer_rut_key && rut_i64 > 0 {
            c_stmt.query_row(params![rut_i64], map_company_row)
        } else {
            c_stmt.query_row(params![rut_clean], map_company_row)
        }
        .optional()
        .map_err(|e| format!("No se pudo leer la ficha de la empresa: {}", e))?;

        let Some(mut detail) = row_opt else {
            return Ok(None);
        };

        let history = if self.legacy_history_cols {
            let mut h_stmt = self
                .conn
                .prepare_cached(
                    "
                    SELECT anio_comercial, tramo_ventas, n_trabajadores, tramo_capital_positivo,
                           tramo_capital_negativo, rubro, actividad_economica, region, comuna
                    FROM company_history
                    WHERE rut_digits = ?1
                    ORDER BY anio_comercial ASC
                    ",
                )
                .map_err(|e| format!("No se pudo preparar el historial anual: {}", e))?;
            let mapper = |row: &rusqlite::Row<'_>| {
                Ok(YearlyRecord {
                    anio_comercial: row.get(0)?,
                    tramo_ventas: row.get(1)?,
                    n_trabajadores: row.get(2)?,
                    tramo_capital_positivo: row.get(3)?,
                    tramo_capital_negativo: row.get(4)?,
                    rubro: fix_utf8_mojibake(&row.get::<_, String>(5)?),
                    actividad_economica: fix_utf8_mojibake(&row.get::<_, String>(6)?),
                    region: fix_utf8_mojibake(&row.get::<_, String>(7)?),
                    comuna: fix_utf8_mojibake(&row.get::<_, String>(8)?),
                })
            };
            if self.integer_rut_key && rut_i64 > 0 {
                h_stmt
                    .query_map(params![rut_i64], mapper)
                    .map_err(|e| format!("No se pudo consultar el historial anual: {}", e))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| format!("No se pudo leer el historial anual: {}", e))?
            } else {
                h_stmt
                    .query_map(params![rut_clean], mapper)
                    .map_err(|e| format!("No se pudo consultar el historial anual: {}", e))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| format!("No se pudo leer el historial anual: {}", e))?
            }
        } else {
            let mut h_stmt = self
                .conn
                .prepare_cached(
                    "
                    SELECT anio_comercial, tramo_ventas, n_trabajadores, tramo_capital_positivo,
                           tramo_capital_negativo
                    FROM company_history
                    WHERE rut_digits = ?1
                    ORDER BY anio_comercial ASC
                    ",
                )
                .map_err(|e| format!("No se pudo preparar el historial anual: {}", e))?;
            let mapper = |row: &rusqlite::Row<'_>| {
                Ok(YearlyRecord {
                    anio_comercial: row.get(0)?,
                    tramo_ventas: row.get(1)?,
                    n_trabajadores: row.get(2)?,
                    tramo_capital_positivo: row.get(3)?,
                    tramo_capital_negativo: row.get(4)?,
                    rubro: String::new(),
                    actividad_economica: String::new(),
                    region: String::new(),
                    comuna: String::new(),
                })
            };
            if self.integer_rut_key && rut_i64 > 0 {
                h_stmt
                    .query_map(params![rut_i64], mapper)
                    .map_err(|e| format!("No se pudo consultar el historial anual: {}", e))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| format!("No se pudo leer el historial anual: {}", e))?
            } else {
                h_stmt
                    .query_map(params![rut_clean], mapper)
                    .map_err(|e| format!("No se pudo consultar el historial anual: {}", e))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| format!("No se pudo leer el historial anual: {}", e))?
            }
        };

        detail.history = history;
        Ok(Some(detail))
    }
}

/// Consulta puntual de razón social por RUT (`O(log N)`).
pub fn lookup_company_name_by_rut(db_path: &Path, rut_num: u32) -> Option<String> {
    if rut_num == 0 || !db_path.exists() {
        return None;
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(1500));
    let name_opt: Option<String> = conn
        .query_row(
            "SELECT razon_social FROM companies WHERE rut_digits = ?1",
            params![rut_num as i64],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .or_else(|| {
            let rut_s = rut_num.to_string();
            conn.query_row(
                "SELECT razon_social FROM companies WHERE rut_digits = ?1",
                params![rut_s],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
        });
    name_opt
        .map(|s| fix_utf8_mojibake(s.trim()))
        .filter(|s| !s.is_empty())
}

/// Simple bounded LRU cache for `CompanyDetail` lookups.
pub struct ProfileLruCache {
    capacity: usize,
    map: HashMap<u32, CompanyDetail>,
    order: VecDeque<u32>,
}

impl ProfileLruCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(8),
            map: HashMap::with_capacity(capacity.max(8)),
            order: VecDeque::with_capacity(capacity.max(8)),
        }
    }

    pub fn get(&mut self, node_id: u32) -> Option<&CompanyDetail> {
        if self.map.contains_key(&node_id) {
            if let Some(pos) = self.order.iter().position(|&id| id == node_id) {
                self.order.remove(pos);
            }
            self.order.push_back(node_id);
            self.map.get(&node_id)
        } else {
            None
        }
    }

    pub fn insert(&mut self, node_id: u32, detail: CompanyDetail) {
        if self.map.contains_key(&node_id) {
            if let Some(pos) = self.order.iter().position(|&id| id == node_id) {
                self.order.remove(pos);
            }
        } else if self.order.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
        self.order.push_back(node_id);
        self.map.insert(node_id, detail);
    }
}
