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
}

impl DetailDatabase {
    pub fn open_readonly<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        let conn = Connection::open_with_flags(
            &path_buf,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("No se pudo abrir {}: {}", path_buf.display(), e))?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));
        let _ = conn.execute_batch(
            "PRAGMA mmap_size = 536870912; PRAGMA cache_size = -32000; PRAGMA temp_store = MEMORY;",
        );
        Ok(Self {
            conn,
            path: path_buf,
        })
    }

    #[allow(dead_code)]
    pub fn open_rw<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path_buf = path.as_ref().to_path_buf();
        if let Some(parent) = path_buf.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("No se pudo crear carpeta {}: {}", parent.display(), e))?;
            }
        }
        let conn = Connection::open(&path_buf)
            .map_err(|e| format!("No se pudo abrir {}: {}", path_buf.display(), e))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -64000;
            PRAGMA mmap_size = 536870912;
            ",
        )
        .map_err(|e| format!("Error PRAGMA SQLite: {}", e))?;
        let db = Self {
            conn,
            path: path_buf,
        };
        db.init_schema()?;
        Ok(db)
    }

    #[allow(dead_code)]
    pub fn init_schema(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS companies (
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

                CREATE TABLE IF NOT EXISTS company_history (
                    rut_digits             TEXT NOT NULL,
                    anio_comercial         INTEGER NOT NULL,
                    tramo_ventas           INTEGER NOT NULL DEFAULT 0,
                    n_trabajadores         INTEGER NOT NULL DEFAULT 0,
                    tramo_capital_positivo INTEGER,
                    tramo_capital_negativo INTEGER,
                    rubro                  TEXT NOT NULL DEFAULT '',
                    actividad_economica    TEXT NOT NULL DEFAULT '',
                    region                 TEXT NOT NULL DEFAULT '',
                    comuna                 TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (rut_digits, anio_comercial)
                ) WITHOUT ROWID;

                CREATE TABLE IF NOT EXISTS ownership (
                    rut_sociedad TEXT NOT NULL,
                    rut_socio    TEXT NOT NULL,
                    porcentaje   REAL
                );
                ",
            )
            .map_err(|e| format!("Error creando esquema SQLite: {}", e))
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
        let row_opt = self
            .conn
            .query_row(
                "
                SELECT rut_digits, dv, razon_social, ultimo_anio, tramo_ventas, n_trabajadores,
                       tramo_capital_positivo, tramo_capital_negativo, rubro, subrubro,
                       actividad_economica, region, provincia, comuna, tipo_contribuyente,
                       subtipo_contribuyente, fecha_inicio_actividades, fecha_termino_giro
                FROM companies
                WHERE rut_digits = ?1
                ",
                params![rut_digits],
                |row| {
                    Ok(CompanyDetail {
                        rut_digits: row.get(0)?,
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
                },
            )
            .optional()
            .map_err(|e| format!("Error consultando empresa: {}", e))?;

        let Some(mut detail) = row_opt else {
            return Ok(None);
        };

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
            .map_err(|e| format!("Error preparando historial: {}", e))?;

        let history = h_stmt
            .query_map(params![rut_digits], |row| {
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
            })
            .map_err(|e| format!("Error consultando historial: {}", e))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("Error leyendo fila historial: {}", e))?;

        detail.history = history;
        Ok(Some(detail))
    }
}

/// Fast primary-key lookup (`O(log N)`, `< 1 ms`) returning the company's legal name
/// without loading the 187 MB `portal_chile_graph.bin` into RAM.
pub fn lookup_company_name_by_rut(db_path: &Path, rut_num: u32) -> Option<String> {
    if rut_num == 0 || !db_path.exists() {
        return None;
    }
    let db = DetailDatabase::open_readonly(db_path).ok()?;
    let rut_s = rut_num.to_string();
    let name_opt: Option<String> = db
        .conn
        .query_row(
            "SELECT razon_social FROM companies WHERE rut_digits = ?1",
            params![rut_s],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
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
